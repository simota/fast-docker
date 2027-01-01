//! YAML for `compose`: documents read the way gopkg.in/yaml.v3 decodes them
//! into `interface{}` (scalar resolution, merge keys, `!reset`/`!override`
//! tags as compose-go's ResetProcessor records them), and a writer that
//! prints a tree the way yaml.v3's encoder does with an indent of 2.

use anyhow::{anyhow, bail, Result};
use serde_json::{Map, Number, Value};
use std::collections::HashMap;
use std::ffi::CStr;
use std::mem::MaybeUninit;
use unsafe_libyaml as unsafe_sys;

#[derive(Clone, Debug)]
enum Node {
    Scalar { value: String, tag: Option<String>, plain: bool, line: usize },
    Seq { items: Vec<Node>, tag: Option<String> },
    Map { entries: Vec<(Node, Node)>, tag: Option<String> },
}

impl Node {
    fn tag(&self) -> Option<&str> {
        match self {
            Node::Scalar { tag, .. } | Node::Seq { tag, .. } | Node::Map { tag, .. } => tag.as_deref(),
        }
    }
}

struct Parser {
    sys: *mut unsafe_sys::yaml_parser_t,
    _input: Vec<u8>,
}

impl Drop for Parser {
    fn drop(&mut self) {
        unsafe {
            unsafe_sys::yaml_parser_delete(self.sys);
            drop(Box::from_raw(self.sys as *mut MaybeUninit<unsafe_sys::yaml_parser_t>));
        }
    }
}

enum Event {
    DocumentEnd,
    StreamEnd,
    Alias(String),
    Scalar { anchor: Option<String>, tag: Option<String>, value: String, plain: bool, line: usize },
    SeqStart { anchor: Option<String>, tag: Option<String> },
    SeqEnd,
    MapStart { anchor: Option<String>, tag: Option<String> },
    MapEnd,
    Other,
}

unsafe fn c_string(p: *const u8) -> Option<String> {
    if p.is_null() {
        None
    } else {
        Some(CStr::from_ptr(p as *const std::ffi::c_char).to_string_lossy().into_owned())
    }
}

impl Parser {
    fn new(input: &[u8]) -> Parser {
        let input = input.to_vec();
        let raw = Box::into_raw(Box::new(MaybeUninit::<unsafe_sys::yaml_parser_t>::uninit())) as *mut unsafe_sys::yaml_parser_t;
        unsafe {
            assert!(!unsafe_sys::yaml_parser_initialize(raw).fail, "libyaml parser initialisation failed");
            unsafe_sys::yaml_parser_set_encoding(raw, unsafe_sys::YAML_UTF8_ENCODING);
            unsafe_sys::yaml_parser_set_input_string(raw, input.as_ptr(), input.len() as u64);
        }
        Parser { sys: raw, _input: input }
    }

    fn error(&self) -> anyhow::Error {
        unsafe {
            let p = &*self.sys;
            let problem = c_string(p.problem as *const u8).unwrap_or_else(|| "unknown error".into());
            let line = if p.problem_mark.line > 0 || p.context.is_null() { p.problem_mark.line } else { p.context_mark.line };
            anyhow!("yaml: line {}: {}", line + 1, problem)
        }
    }

    fn next(&mut self) -> Result<Event> {
        let mut ev = MaybeUninit::<unsafe_sys::yaml_event_t>::uninit();
        unsafe {
            if unsafe_sys::yaml_parser_parse(self.sys, ev.as_mut_ptr()).fail {
                return Err(self.error());
            }
            let e = &*ev.as_ptr();
            let out = match e.type_ {
                unsafe_sys::YAML_DOCUMENT_END_EVENT => Event::DocumentEnd,
                unsafe_sys::YAML_STREAM_END_EVENT => Event::StreamEnd,
                unsafe_sys::YAML_ALIAS_EVENT => Event::Alias(c_string(e.data.alias.anchor).unwrap_or_default()),
                unsafe_sys::YAML_SCALAR_EVENT => {
                    let s = e.data.scalar;
                    let bytes = std::slice::from_raw_parts(s.value, s.length as usize);
                    Event::Scalar {
                        anchor: c_string(s.anchor),
                        tag: c_string(s.tag),
                        value: String::from_utf8_lossy(bytes).into_owned(),
                        plain: s.style == unsafe_sys::YAML_PLAIN_SCALAR_STYLE,
                        line: e.start_mark.line as usize + 1,
                    }
                }
                unsafe_sys::YAML_SEQUENCE_START_EVENT => Event::SeqStart { anchor: c_string(e.data.sequence_start.anchor), tag: c_string(e.data.sequence_start.tag) },
                unsafe_sys::YAML_SEQUENCE_END_EVENT => Event::SeqEnd,
                unsafe_sys::YAML_MAPPING_START_EVENT => Event::MapStart { anchor: c_string(e.data.mapping_start.anchor), tag: c_string(e.data.mapping_start.tag) },
                unsafe_sys::YAML_MAPPING_END_EVENT => Event::MapEnd,
                _ => Event::Other,
            };
            unsafe_sys::yaml_event_delete(ev.as_mut_ptr());
            Ok(out)
        }
    }
}

enum Frame {
    Seq(Vec<Node>, Option<String>, Option<String>),
    Map(Vec<(Node, Node)>, Option<Node>, Option<String>, Option<String>),
}

fn parse_documents(text: &[u8]) -> Result<Vec<Node>> {
    let mut p = Parser::new(text);
    let mut docs = Vec::new();
    let mut anchors: HashMap<String, Node> = HashMap::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut root: Option<Node> = None;
    loop {
        let node = match p.next()? {
            Event::StreamEnd => break,
            Event::DocumentEnd => {
                if let Some(r) = root.take() {
                    docs.push(r);
                }
                anchors.clear();
                continue;
            }
            Event::Other => continue,
            Event::Alias(a) => anchors.get(&a).cloned().ok_or_else(|| anyhow!("yaml: unknown anchor '{}' referenced", a))?,
            Event::Scalar { anchor, tag, value, plain, line } => {
                let n = Node::Scalar { value, tag, plain, line };
                if let Some(a) = anchor {
                    anchors.insert(a, n.clone());
                }
                n
            }
            Event::SeqStart { anchor, tag } => {
                stack.push(Frame::Seq(Vec::new(), tag, anchor));
                continue;
            }
            Event::MapStart { anchor, tag } => {
                stack.push(Frame::Map(Vec::new(), None, tag, anchor));
                continue;
            }
            Event::SeqEnd | Event::MapEnd => {
                let (n, anchor) = match stack.pop() {
                    Some(Frame::Seq(items, tag, anchor)) => (Node::Seq { items, tag }, anchor),
                    Some(Frame::Map(entries, _, tag, anchor)) => (Node::Map { entries, tag }, anchor),
                    None => bail!("yaml: unbalanced collection end"),
                };
                if let Some(a) = anchor {
                    anchors.insert(a, n.clone());
                }
                n
            }
        };
        match stack.last_mut() {
            None => root = Some(node),
            Some(Frame::Seq(items, ..)) => items.push(node),
            Some(Frame::Map(entries, pending, ..)) => match pending.take() {
                None => *pending = Some(node),
                Some(k) => entries.push((k, node)),
            },
        }
    }
    Ok(docs)
}

/// A key path as compose-go's `tree.Path` builds it.
pub type Path = Vec<String>;

pub fn path_matches(path: &[String], pattern: &str) -> bool {
    let parts: Vec<&str> = pattern.split('.').collect();
    parts.len() == path.len() && parts.iter().zip(path).all(|(p, s)| *p == "*" || p == s)
}

pub fn path_string(path: &[String]) -> String {
    path.join(".")
}

/// compose-go `ResetProcessor`.
#[derive(Clone, Default, Debug)]
pub struct Resets(Vec<Path>);

impl Resets {
    pub fn apply(&self, target: &mut Value) {
        self.apply_at(target, &mut Vec::new());
    }

    fn apply_at(&self, target: &mut Value, path: &mut Path) {
        match target {
            Value::Object(m) => {
                let keys: Vec<String> = m.keys().cloned().collect();
                for k in keys {
                    path.push(k.clone());
                    if self.0.iter().any(|p| path_matches(path, &p.join("."))) {
                        m.remove(&k);
                    } else if let Some(e) = m.get_mut(&k) {
                        self.apply_at(e, path);
                    }
                    path.pop();
                }
            }
            Value::Array(a) => {
                for (i, e) in a.iter_mut().enumerate() {
                    path.push(format!("[{}]", i));
                    if !self.0.iter().any(|p| path_matches(path, &p.join("."))) {
                        self.apply_at(e, path);
                    }
                    path.pop();
                }
            }
            _ => {}
        }
    }

    fn resolve(&mut self, node: Node, path: &Path) -> Option<Node> {
        let mut path = path.clone();
        if let Some(i) = path.iter().skip(1).position(|s| s == "<<") {
            path.remove(i + 1);
        }
        match node.tag() {
            Some("!reset") => {
                self.0.push(path);
                return None;
            }
            Some("!override") => {
                self.0.push(path);
                return Some(node);
            }
            _ => {}
        }
        match node {
            Node::Seq { items, tag } => {
                let mut out = Vec::new();
                for (i, v) in items.into_iter().enumerate() {
                    let mut next = path.clone();
                    next.push(i.to_string());
                    if let Some(r) = self.resolve(v, &next) {
                        out.push(r);
                    }
                }
                Some(Node::Seq { items: out, tag })
            }
            Node::Map { entries, tag } => {
                let mut out = Vec::new();
                for (k, v) in entries {
                    let mut next = path.clone();
                    next.push(match &k {
                        Node::Scalar { value, .. } => value.clone(),
                        _ => String::new(),
                    });
                    if let Some(r) = self.resolve(v, &next) {
                        out.push((k, r));
                    }
                }
                Some(Node::Map { entries: out, tag })
            }
            s => Some(s),
        }
    }
}

/// The YAML documents of a compose file, each decoded as yaml.v3 decodes
/// into `interface{}`, with the paths it tags `!reset`/`!override`.
pub fn load_documents(text: &[u8]) -> Result<Vec<(Value, Resets)>> {
    let mut out = Vec::new();
    for doc in parse_documents(text)? {
        let mut resets = Resets::default();
        let resolved = resets.resolve(doc, &Vec::new());
        let v = match resolved {
            Some(n) => decode(&n, "")?,
            None => Value::Null,
        };
        out.push((v, resets));
    }
    Ok(out)
}

/// yaml.v3 `resolvableTag`: other tags keep the scalar a string.
fn resolvable(tag: Option<&str>) -> bool {
    matches!(tag, None | Some("tag:yaml.org,2002:bool" | "tag:yaml.org,2002:null" | "tag:yaml.org,2002:int" | "tag:yaml.org,2002:float" | "tag:yaml.org,2002:timestamp"))
}

fn decode(node: &Node, prefix: &str) -> Result<Value> {
    match node {
        Node::Scalar { value, tag, plain, .. } => Ok(if *plain && resolvable(tag.as_deref()) { resolve_plain(value) } else { Value::String(value.clone()) }),
        Node::Seq { items, .. } => {
            let mut out = Vec::with_capacity(items.len());
            for (i, it) in items.iter().enumerate() {
                out.push(decode(it, &format!("{}[{}]", prefix, i))?);
            }
            Ok(Value::Array(out))
        }
        Node::Map { entries, .. } => {
            let mut out = Map::new();
            let mut lines: HashMap<String, usize> = HashMap::new();
            let mut merges: Vec<&Node> = Vec::new();
            let mut dup_errors: Vec<String> = Vec::new();
            for (k, v) in entries {
                let (key, line) = match k {
                    Node::Scalar { value, plain: true, tag: None, .. } if value == "<<" => {
                        merges.push(v);
                        continue;
                    }
                    Node::Scalar { value, tag, plain, line } => {
                        let resolved = if *plain && resolvable(tag.as_deref()) { resolve_plain(value) } else { Value::String(value.clone()) };
                        match resolved {
                            Value::String(s) => (s, *line),
                            other => {
                                let location = if prefix.is_empty() { "at top level".to_string() } else { format!("in {}", prefix) };
                                bail!("non-string key {}: {}", location, go_key_repr(&other));
                            }
                        }
                    }
                    _ => bail!("non-string key in {}", if prefix.is_empty() { "top level" } else { prefix }),
                };
                if let Some(first) = lines.get(&key) {
                    dup_errors.push(format!("  line {}: mapping key {:?} already defined at line {}", line, key, first));
                    continue;
                }
                lines.insert(key.clone(), line);
                let next = if prefix.is_empty() { key.clone() } else { format!("{}.{}", prefix, key) };
                out.insert(key, decode(v, &next)?);
            }
            if !dup_errors.is_empty() {
                bail!("yaml: unmarshal errors:\n{}", dup_errors.join("\n"));
            }
            for m in merges {
                let sources: Vec<&Node> = match m {
                    Node::Map { .. } => vec![m],
                    Node::Seq { items, .. } => items.iter().collect(),
                    _ => bail!("map merge requires map or sequence of maps as the value"),
                };
                for src in sources {
                    match decode(src, prefix)? {
                        Value::Object(sm) => {
                            for (k, v) in sm {
                                out.entry(k).or_insert(v);
                            }
                        }
                        _ => bail!("map merge requires map or sequence of maps as the value"),
                    }
                }
            }
            Ok(Value::Object(out))
        }
    }
}

fn go_key_repr(v: &Value) -> String {
    match v {
        Value::Null => "<nil>".into(),
        Value::String(s) => format!("{:?}", s),
        other => crate::compose_model::go_sprint(other),
    }
}

/// yaml.v3's `resolve` for an untagged plain scalar, as `interface{}`.
fn resolve_plain(s: &str) -> Value {
    match s {
        "" | "~" | "null" | "Null" | "NULL" => return Value::Null,
        "true" | "True" | "TRUE" => return Value::Bool(true),
        "false" | "False" | "FALSE" => return Value::Bool(false),
        _ => {}
    }
    match s.as_bytes()[0] {
        b'0'..=b'9' | b'+' | b'-' => {
            if is_timestamp(s) {
                return Value::String(s.into());
            }
            let plain = s.replace('_', "");
            if let Some(i) = go_parse_int(&plain) {
                return Value::Number(i.into());
            }
            if let Some(u) = go_parse_uint(&plain) {
                return Value::Number(u.into());
            }
            if is_yaml_float(&plain) {
                if let Some(n) = plain.parse::<f64>().ok().and_then(Number::from_f64) {
                    return Value::Number(n);
                }
            }
            for (prefix, radix, neg) in [("0b", 2, false), ("-0b", 2, true), ("0o", 8, false), ("-0o", 8, true)] {
                if let Some(rest) = plain.strip_prefix(prefix) {
                    if let Ok(v) = i64::from_str_radix(rest, radix) {
                        return Value::Number((if neg { -v } else { v }).into());
                    }
                }
            }
            Value::String(s.into())
        }
        b'.' => match go_parse_float(s).and_then(Number::from_f64) {
            Some(n) => Value::Number(n),
            None => Value::String(s.into()),
        },
        _ => Value::String(s.into()),
    }
}

fn go_parse_float(s: &str) -> Option<f64> {
    let lower = s.to_ascii_lowercase();
    if lower.contains("inf") || lower.contains("nan") {
        return None;
    }
    s.parse::<f64>().ok()
}

fn is_yaml_float(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let digits = |i: &mut usize| {
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        *i - start
    };
    if i < b.len() && b[i] == b'.' {
        i += 1;
        if digits(&mut i) == 0 {
            return false;
        }
    } else {
        if digits(&mut i) == 0 {
            return false;
        }
        if i < b.len() && b[i] == b'.' {
            i += 1;
            digits(&mut i);
        }
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        if digits(&mut i) == 0 {
            return false;
        }
    }
    i == b.len()
}

fn split_sign(s: &str) -> (bool, &str) {
    match s.as_bytes().first() {
        Some(b'+') => (false, &s[1..]),
        Some(b'-') => (true, &s[1..]),
        _ => (false, s),
    }
}

fn base0_digits(s: &str) -> Option<(u32, &str)> {
    let lower = s.get(..2).map(|p| p.to_ascii_lowercase());
    match lower.as_deref() {
        Some("0x") => Some((16, &s[2..])),
        Some("0o") => Some((8, &s[2..])),
        Some("0b") => Some((2, &s[2..])),
        _ if s.len() > 1 && s.starts_with('0') => Some((8, &s[1..])),
        _ => Some((10, s)),
    }
}

/// Go's `strconv.ParseInt(s, 0, 64)`.
pub fn go_parse_int(s: &str) -> Option<i64> {
    let (neg, rest) = split_sign(s);
    let (radix, digits) = base0_digits(rest)?;
    if digits.is_empty() || digits.starts_with(['+', '-']) {
        return None;
    }
    let mag = u64::from_str_radix(digits, radix).ok()?;
    if neg {
        if mag <= i64::MAX as u64 + 1 {
            Some((mag as i128).wrapping_neg() as i64)
        } else {
            None
        }
    } else {
        i64::try_from(mag).ok()
    }
}

fn go_parse_uint(s: &str) -> Option<u64> {
    if s.starts_with(['+', '-']) {
        return None;
    }
    let (radix, digits) = base0_digits(s)?;
    if digits.is_empty() {
        return None;
    }
    u64::from_str_radix(digits, radix).ok()
}

fn is_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 5 || !b[..4].iter().all(u8::is_ascii_digit) || b[4] != b'-' {
        return false;
    }
    let num = |i: &mut usize, max: usize| -> Option<u32> {
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() && *i - start < max {
            *i += 1;
        }
        if *i == start {
            None
        } else {
            s[start..*i].parse().ok()
        }
    };
    let mut i = 5;
    let Some(month) = num(&mut i, 2) else { return false };
    if i >= b.len() || b[i] != b'-' {
        return false;
    }
    i += 1;
    let Some(day) = num(&mut i, 2) else { return false };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return false;
    }
    if i == b.len() {
        return true;
    }
    let sep = b[i];
    if !matches!(sep, b'T' | b't' | b' ') {
        return false;
    }
    i += 1;
    for (k, max) in [(0, 23), (1, 59), (2, 59)] {
        let Some(v) = num(&mut i, 2) else { return false };
        if v > max {
            return false;
        }
        if k < 2 {
            if i >= b.len() || b[i] != b':' {
                return false;
            }
            i += 1;
        }
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        if num(&mut i, 9).is_none() {
            return false;
        }
    }
    if i == b.len() {
        return sep == b' ';
    }
    if sep == b' ' {
        return false;
    }
    match b[i] {
        b'Z' => i + 1 == b.len(),
        b'+' | b'-' => {
            i += 1;
            let ok = num(&mut i, 2).is_some() && i < b.len() && b[i] == b':';
            if !ok {
                return false;
            }
            i += 1;
            num(&mut i, 2).is_some() && i == b.len()
        }
        _ => false,
    }
}

/// True when yaml.v3 would not read `s` back as a plain string, so its
/// encoder quotes it.
fn resolves_non_string(s: &str) -> bool {
    match s {
        "" | "~" | "null" | "Null" | "NULL" | "true" | "True" | "TRUE" | "false" | "False" | "FALSE" | ".nan" | ".NaN" | ".NAN" | ".inf" | ".Inf" | ".INF" | "+.inf" | "+.Inf" | "+.INF" | "-.inf" | "-.Inf" | "-.INF" | "<<" => return true,
        _ => {}
    }
    match s.as_bytes()[0] {
        b'0'..=b'9' | b'+' | b'-' => {
            if is_timestamp(s) {
                return true;
            }
            let plain = s.replace('_', "");
            go_parse_int(&plain).is_some()
                || go_parse_uint(&plain).is_some()
                || (is_yaml_float(&plain) && plain.parse::<f64>().is_ok())
                || [("0b", 2), ("-0b", 2), ("0o", 8), ("-0o", 8)].iter().any(|(p, r)| plain.strip_prefix(p).is_some_and(|d| i64::from_str_radix(d, *r).is_ok()))
        }
        b'.' => s.parse::<f64>().is_ok(),
        _ => false,
    }
}

fn is_old_bool(s: &str) -> bool {
    matches!(s, "y" | "Y" | "yes" | "Yes" | "YES" | "on" | "On" | "ON" | "n" | "N" | "no" | "No" | "NO" | "off" | "Off" | "OFF")
}

fn is_base60_float(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    if i >= b.len() || !b[i].is_ascii_digit() {
        return false;
    }
    while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
        i += 1;
    }
    let mut groups = 0;
    while i < b.len() && b[i] == b':' {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() && i - start < 2 {
            i += 1;
        }
        let g = &s[start..i];
        let ok = match g.len() {
            1 => true,
            2 => g.as_bytes()[0] <= b'5',
            _ => false,
        };
        if !ok {
            return false;
        }
        groups += 1;
    }
    if groups == 0 {
        return false;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
            i += 1;
        }
    }
    i == b.len()
}

#[derive(Clone, Debug, PartialEq)]
pub enum Out {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    F32(f32),
    F64(f64),
    Str(String),
    Seq(Vec<Out>),
    Map(Vec<(String, Out)>),
}

/// yaml.v3's mapping key order (`keyList.Less`) for string keys.
pub fn yaml_key_less(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    let ar: Vec<char> = a.chars().collect();
    let br: Vec<char> = b.chars().collect();
    let mut digits = false;
    let mut i = 0;
    while i < ar.len() && i < br.len() {
        if ar[i] == br[i] {
            digits = ar[i].is_ascii_digit();
            i += 1;
            continue;
        }
        let al = ar[i].is_alphabetic();
        let bl = br[i].is_alphabetic();
        if al && bl {
            return ar[i].cmp(&br[i]);
        }
        if al || bl {
            let a_first = if digits { al } else { bl };
            return if a_first { Less } else { Greater };
        }
        let (mut an, mut bn): (i64, i64) = (0, 0);
        if ar[i] == '0' || br[i] == '0' {
            let mut j = i;
            while j > 0 && ar[j - 1].is_ascii_digit() {
                j -= 1;
                if ar[j] != '0' {
                    an = 1;
                    bn = 1;
                    break;
                }
            }
        }
        let mut ai = i;
        while ai < ar.len() && ar[ai].is_ascii_digit() {
            an = an.wrapping_mul(10).wrapping_add(ar[ai] as i64 - '0' as i64);
            ai += 1;
        }
        let mut bi = i;
        while bi < br.len() && br[bi].is_ascii_digit() {
            bn = bn.wrapping_mul(10).wrapping_add(br[bi] as i64 - '0' as i64);
            bi += 1;
        }
        if an != bn {
            return an.cmp(&bn);
        }
        if ai != bi {
            return ai.cmp(&bi);
        }
        return ar[i].cmp(&br[i]);
    }
    ar.len().cmp(&br.len())
}

/// The document yaml.v3's encoder writes for `v` (indent 2).
pub fn to_yaml(v: &Out) -> String {
    let mut o = String::new();
    match v {
        Out::Map(e) if !e.is_empty() => write_map(&mut o, e, 0, false),
        Out::Seq(s) if !s.is_empty() => write_seq(&mut o, s, 0, false),
        other => {
            write_scalar(&mut o, other, 0, false);
        }
    }
    o
}

fn write_value(o: &mut String, v: &Out, indent: usize) {
    match v {
        Out::Map(e) if !e.is_empty() => {
            o.push('\n');
            write_map(o, e, indent + 2, false);
        }
        Out::Seq(s) if !s.is_empty() => {
            o.push('\n');
            write_seq(o, s, indent + 2, false);
        }
        other => {
            o.push(' ');
            write_scalar(o, other, indent, false);
        }
    }
}

fn write_map(o: &mut String, entries: &[(String, Out)], indent: usize, inline_first: bool) {
    for (i, (k, v)) in entries.iter().enumerate() {
        if !(i == 0 && inline_first) {
            o.push_str(&" ".repeat(indent));
        }
        o.push_str(&scalar_text(k, indent, true));
        o.push(':');
        write_value(o, v, indent);
    }
}

fn write_seq(o: &mut String, items: &[Out], indent: usize, inline_first: bool) {
    for (i, it) in items.iter().enumerate() {
        if !(i == 0 && inline_first) {
            o.push_str(&" ".repeat(indent));
        }
        o.push('-');
        match it {
            Out::Map(e) if !e.is_empty() => {
                o.push(' ');
                write_map(o, e, indent + 2, true);
            }
            Out::Seq(s) if !s.is_empty() => {
                o.push(' ');
                write_seq(o, s, indent + 2, true);
            }
            other => {
                o.push(' ');
                write_scalar(o, other, indent, false);
            }
        }
    }
}

fn write_scalar(o: &mut String, v: &Out, indent: usize, key: bool) {
    let text = match v {
        Out::Null => "null".to_string(),
        Out::Bool(b) => b.to_string(),
        Out::Int(i) => i.to_string(),
        Out::Uint(u) => u.to_string(),
        Out::F32(f) => crate::compose_model::go_format_g(*f as f64, true),
        Out::F64(f) => crate::compose_model::go_format_g(*f, false),
        Out::Str(s) => scalar_text(s, indent, key),
        Out::Map(_) => "{}".to_string(),
        Out::Seq(_) => "[]".to_string(),
    };
    o.push_str(&text);
    if !text.ends_with('\n') {
        o.push('\n');
    }
}

struct Analysis {
    block_plain: bool,
    single_quoted: bool,
    block: bool,
    multiline: bool,
}

fn is_break(c: char) -> bool {
    matches!(c, '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

fn is_blankz(c: Option<char>) -> bool {
    match c {
        None => true,
        Some(c) => c == ' ' || c == '\t' || is_break(c) || c == '\0',
    }
}

fn is_printable(c: char) -> bool {
    let c = c as u32;
    c == 0x0A || (0x20..=0x7E).contains(&c) || c == 0x85 || (0xA0..=0xD7FF).contains(&c) || ((0xE000..=0xFFFD).contains(&c) && c != 0xFEFF) || (0x10000..=0x10FFFF).contains(&c)
}

fn analyze(s: &str) -> Analysis {
    let chars: Vec<char> = s.chars().collect();
    let (mut block_ind, mut flow_ind) = (false, false);
    let (mut line_breaks, mut special) = (false, false);
    let (mut leading_space, mut leading_break, mut trailing_space, mut trailing_break) = (false, false, false, false);
    let (mut break_space, mut space_break) = (false, false);
    let (mut prev_space, mut prev_break) = (false, false);
    if (s.starts_with("---") || s.starts_with("...")) && is_blankz(chars.get(3).copied()) {
        block_ind = true;
        flow_ind = true;
    }
    let mut preceded_ws = true;
    let mut followed_ws = is_blankz(chars.get(1).copied());
    let n = chars.len();
    for (i, &c) in chars.iter().enumerate() {
        if i == 0 {
            if "#,[]{}&*!|>'\"%@`".contains(c) {
                flow_ind = true;
                block_ind = true;
            }
            if c == '?' || c == ':' {
                flow_ind = true;
                if followed_ws {
                    block_ind = true;
                }
            }
            if c == '-' && followed_ws {
                flow_ind = true;
                block_ind = true;
            }
        } else {
            if ",?[]{}".contains(c) {
                flow_ind = true;
            }
            if c == ':' {
                flow_ind = true;
                if followed_ws {
                    block_ind = true;
                }
            }
            if c == '#' && preceded_ws {
                flow_ind = true;
                block_ind = true;
            }
        }
        if !is_printable(c) || c == '\u{FEFF}' {
            special = true;
        }
        if is_break(c) {
            line_breaks = true;
        }
        if c == ' ' {
            if i == 0 {
                leading_space = true;
            }
            if i == n - 1 {
                trailing_space = true;
            }
            if prev_break {
                break_space = true;
            }
            prev_space = true;
            prev_break = false;
        } else if is_break(c) {
            if i == 0 {
                leading_break = true;
            }
            if i == n - 1 {
                trailing_break = true;
            }
            if prev_space {
                space_break = true;
            }
            prev_break = true;
            prev_space = false;
        } else {
            prev_space = false;
            prev_break = false;
        }
        preceded_ws = is_blankz(Some(c));
        followed_ws = is_blankz(chars.get(i + 2).copied());
    }
    let mut a = Analysis { block_plain: true, single_quoted: true, block: true, multiline: line_breaks };
    if leading_space || leading_break || trailing_space || trailing_break {
        a.block_plain = false;
    }
    if trailing_space {
        a.block = false;
    }
    if break_space {
        a.block_plain = false;
        a.single_quoted = false;
    }
    if space_break || special {
        a.block_plain = false;
        a.single_quoted = false;
        a.block = false;
    }
    if line_breaks {
        a.block_plain = false;
    }
    if block_ind {
        a.block_plain = false;
    }
    let _ = flow_ind;
    a
}

#[derive(PartialEq)]
enum Style {
    Plain,
    Single,
    Double,
    Literal,
}

fn scalar_text(s: &str, indent: usize, key: bool) -> String {
    let mut style = if s.contains('\n') {
        Style::Literal
    } else if resolves_non_string(s) || is_base60_float(s) || is_old_bool(s) {
        Style::Double
    } else {
        Style::Plain
    };
    let a = analyze(s);
    if style == Style::Plain && (!a.block_plain || (s.is_empty() && key)) {
        style = Style::Single;
    }
    if style == Style::Single && !a.single_quoted {
        style = Style::Double;
    }
    if style == Style::Literal && (!a.block || key || a.multiline && key) {
        style = Style::Double;
    }
    match style {
        Style::Plain => s.to_string(),
        Style::Single => format!("'{}'", s.replace('\'', "''")),
        Style::Double => double_quoted(s),
        Style::Literal => literal(s, indent),
    }
}

fn double_quoted(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        let escape = !is_printable(c) || c == '\u{FEFF}' || is_break(c) || c == '"' || c == '\\';
        if !escape {
            o.push(c);
            continue;
        }
        match c {
            '\0' => o.push_str("\\0"),
            '\x07' => o.push_str("\\a"),
            '\x08' => o.push_str("\\b"),
            '\t' => o.push_str("\\t"),
            '\n' => o.push_str("\\n"),
            '\x0b' => o.push_str("\\v"),
            '\x0c' => o.push_str("\\f"),
            '\r' => o.push_str("\\r"),
            '\x1b' => o.push_str("\\e"),
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\u{85}' => o.push_str("\\N"),
            '\u{A0}' => o.push_str("\\_"),
            '\u{2028}' => o.push_str("\\L"),
            '\u{2029}' => o.push_str("\\P"),
            c if (c as u32) <= 0xFF => o.push_str(&format!("\\x{:02X}", c as u32)),
            c if (c as u32) <= 0xFFFF => o.push_str(&format!("\\u{:04X}", c as u32)),
            c => o.push_str(&format!("\\U{:08X}", c as u32)),
        }
    }
    o.push('"');
    o
}

fn literal(s: &str, indent: usize) -> String {
    let mut o = String::from("|");
    let first = s.chars().next();
    if first.is_some_and(|c| c == ' ' || is_break(c)) {
        o.push('2');
    }
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    if n == 0 || !is_break(chars[n - 1]) {
        o.push('-');
    } else if n == 1 || is_break(chars[n - 2]) {
        o.push('+');
    }
    o.push('\n');
    let pad = " ".repeat(indent + 2);
    let mut at_line_start = true;
    for c in chars {
        if is_break(c) {
            o.push('\n');
            at_line_start = true;
        } else {
            if at_line_start {
                o.push_str(&pad);
                at_line_start = false;
            }
            o.push(c);
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn yaml_of(v: Value) -> String {
        fn conv(v: &Value) -> Out {
            match v {
                Value::Null => Out::Null,
                Value::Bool(b) => Out::Bool(*b),
                Value::Number(n) => n.as_i64().map(Out::Int).unwrap_or_else(|| Out::F64(n.as_f64().unwrap())),
                Value::String(s) => Out::Str(s.clone()),
                Value::Array(a) => Out::Seq(a.iter().map(conv).collect()),
                Value::Object(m) => {
                    let mut e: Vec<(String, Out)> = m.iter().map(|(k, v)| (k.clone(), conv(v))).collect();
                    e.sort_by(|a, b| yaml_key_less(&a.0, &b.0));
                    Out::Map(e)
                }
            }
        }
        to_yaml(&conv(&v))
    }

    #[test]
    fn plain_scalars_resolve_like_yaml_v3() {
        let docs = load_documents(b"a: 0440\nb: 0o17\nc: 1_000\nd: 0x1F\ne: '0440'\nf: yes\ng: 2001-12-14\nh: ~\ni: 1.5\nj: .5\nk: 09\nl: +1\n").unwrap();
        assert_eq!(docs[0].0, json!({"a": 288, "b": 15, "c": 1000, "d": 31, "e": "0440", "f": "yes", "g": "2001-12-14", "h": null, "i": 1.5, "j": 0.5, "k": 9.0, "l": 1}));
    }

    #[test]
    fn merge_keys_keep_explicit_and_earlier_values() {
        let docs = load_documents(b"x: &a {p: 1, q: 1}\ny: &b {q: 2, r: 2}\nz:\n  <<: [*a, *b]\n  p: 0\n").unwrap();
        assert_eq!(docs[0].0["z"], json!({"p": 0, "q": 1, "r": 2}));
    }

    #[test]
    fn scalars_under_custom_tags_stay_strings_as_in_yaml_v3() {
        let docs = load_documents(b"a: !override -1\nb: !!str 1\nc: !!int 7\n").unwrap();
        assert_eq!(docs[0].0, json!({"a": "-1", "b": "1", "c": 7}));
    }

    #[test]
    fn reset_and_override_tags_are_recorded_by_path() {
        let docs = load_documents(b"services:\n  web:\n    ports: !reset []\n    environment: !override {A: b}\n").unwrap();
        let (v, resets) = &docs[0];
        assert_eq!(v, &json!({"services": {"web": {"environment": {"A": "b"}}}}));
        let mut base = json!({"services": {"web": {"ports": ["80"], "environment": {"Z": "1"}, "image": "x"}}});
        resets.apply(&mut base);
        assert_eq!(base, json!({"services": {"web": {"image": "x"}}}));
    }

    #[test]
    fn duplicate_and_non_string_keys_fail() {
        assert_eq!(load_documents(b"a: 1\na: 2\n").unwrap_err().to_string(), "yaml: unmarshal errors:\n  line 2: mapping key \"a\" already defined at line 1");
        assert_eq!(load_documents(b"services:\n  1: x\n").unwrap_err().to_string(), "non-string key in services: 1");
    }

    #[test]
    fn yaml_v3_key_order() {
        let mut keys = vec!["b.c", "a10", "a9", "A", "_u", "1", "a_b"];
        keys.sort_by(|a, b| yaml_key_less(a, b));
        assert_eq!(keys, vec!["_u", "1", "A", "a_b", "a9", "a10", "b.c"]);
    }

    #[test]
    fn strings_are_quoted_like_yaml_v3() {
        let got = yaml_of(json!({"a": {"e": "yes", "h": "", "i": "*star", "j": "- dash", "k": "a: b", "l": "x #y", "m": " lead", "n": "trail ", "o": "multi\nline\n", "p": "multi\nline", "q": "12:30", "r": "1e3", "t": "2001-12-14", "y": "it's", "z": "tab\there", "u": "µs ok", "list": ["x", {"k": 1, "l": [true]}], "empty": {}, "none": []}}));
        assert_eq!(got, "a:\n  e: \"yes\"\n  empty: {}\n  h: \"\"\n  i: '*star'\n  j: '- dash'\n  k: 'a: b'\n  l: 'x #y'\n  list:\n    - x\n    - k: 1\n      l:\n        - true\n  m: ' lead'\n  \"n\": 'trail '\n  none: []\n  o: |\n    multi\n    line\n  p: |-\n    multi\n    line\n  q: \"12:30\"\n  r: \"1e3\"\n  t: \"2001-12-14\"\n  u: µs ok\n  \"y\": it's\n  z: \"tab\\there\"\n");
    }
}

#[cfg(test)]
#[path = "bug_pbt/compose_yaml_g9.rs"]
mod bug_pbt_g9;
