//! compose-spec.json is vendored verbatim from
//! github.com/compose-spec/compose-go v2.4.7 schema/compose-spec.json
//! (Copyright 2020 The Compose Specification Authors, Apache License 2.0),
//! sha256 e145038bdb404f2cf6d3eca3bf9b62434afcd7f7bea1ee611a1ff41d3b44ce68.
//! It is checked the way compose-go's schema.Validate does with
//! github.com/xeipuuv/gojsonschema, for the keywords the schema uses.

use crate::compose_model::go_sprint;
use anyhow::{bail, Result};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::OnceLock;

const SCHEMA: &str = include_str!("compose-spec.json");

/// fast-docker's own `develop.watch` rule properties, which compose-spec.json
/// does not declare.
pub const FAST_DOCKER_WATCH_EXTENSIONS: [&str; 2] = ["initial_sync", "include"];

fn schema() -> &'static Value {
    static S: OnceLock<Value> = OnceLock::new();
    S.get_or_init(|| {
        let mut s: Value = serde_json::from_str(SCHEMA).expect("vendored compose-spec.json parses");
        let props = &mut s["definitions"]["development"]["properties"]["watch"]["items"]["properties"];
        props[FAST_DOCKER_WATCH_EXTENSIONS[0]] = json!({"type": ["boolean", "string"]});
        props[FAST_DOCKER_WATCH_EXTENSIONS[1]] = json!({"type": ["string", "array"], "items": {"type": "string"}});
        s
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    InvalidType,
    OneOf,
    AnyOf,
    Other,
}

#[derive(Clone)]
struct Error {
    kind: Kind,
    field: String,
    description: String,
}

#[derive(Default)]
struct Outcome {
    errors: Vec<Error>,
    score: i64,
}

struct Validator {
    root: &'static Value,
    regexes: HashMap<String, Regex>,
}

fn field(path: &[String]) -> String {
    if path.is_empty() {
        "(root)".into()
    } else {
        path.join(".")
    }
}

fn is_integer(n: &serde_json::Number) -> bool {
    n.is_i64() || n.is_u64() || n.as_f64().is_some_and(|f| f.fract() == 0.0)
}

fn given_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if is_integer(n) => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn types_of(schema: &Value) -> Vec<String> {
    match &schema["type"] {
        Value::String(t) => vec![t.clone()],
        Value::Array(a) => a.iter().filter_map(Value::as_str).map(String::from).collect(),
        _ => Vec::new(),
    }
}

fn type_allows(types: &[String], v: &Value) -> bool {
    types.is_empty()
        || types.iter().any(|t| match (t.as_str(), v) {
            ("null", Value::Null) | ("boolean", Value::Bool(_)) | ("string", Value::String(_)) | ("array", Value::Array(_)) | ("object", Value::Object(_)) | ("number", Value::Number(_)) => true,
            ("integer", Value::Number(n)) => is_integer(n),
            _ => false,
        })
}

fn types_string(types: &[String]) -> String {
    if types.len() == 1 {
        types[0].clone()
    } else {
        format!("[{}]", types.join(","))
    }
}

fn human_type(t: &str) -> String {
    if let Some(inner) = t.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
        let all: Vec<String> = inner.split(',').map(human_type).collect();
        return format!("{} or {}", all[..all.len() - 1].join(", "), all[all.len() - 1]);
    }
    match t {
        "object" => "mapping".into(),
        "array" => "list".into(),
        other => other.into(),
    }
}

fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| json_equal(p, q)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, p)| y.get(k).is_some_and(|q| json_equal(p, q))),
        _ => a == b,
    }
}

impl Validator {
    fn regex(&mut self, pattern: &str) -> &Regex {
        self.regexes.entry(pattern.to_string()).or_insert_with(|| Regex::new(pattern).expect("compose-spec.json patterns compile"))
    }

    fn resolve(&self, schema: &'static Value) -> &'static Value {
        match schema.get("$ref").and_then(Value::as_str).and_then(|r| r.strip_prefix("#/")) {
            Some(pointer) => self.resolve(self.root.pointer(&format!("/{}", pointer)).expect("compose-spec.json $ref resolves")),
            None => schema,
        }
    }

    fn add(out: &mut Outcome, kind: Kind, path: &[String], description: String) {
        out.errors.push(Error { kind, field: field(path), description });
    }

    fn sub(&mut self, schema: &'static Value, node: &Value, path: &mut Vec<String>) -> Outcome {
        let mut out = Outcome::default();
        self.validate(schema, node, &mut out, path);
        out
    }

    fn validate(&mut self, schema: &'static Value, node: &Value, out: &mut Outcome, path: &mut Vec<String>) {
        let schema = self.resolve(schema);
        let types = types_of(schema);
        if !type_allows(&types, node) {
            Self::add(out, Kind::InvalidType, path, format!("Invalid type. Expected: {}, given: {}", types_string(&types), given_type(node)));
            return;
        }
        self.combinators(schema, node, out, path);
        match node {
            Value::Number(n) => {
                let x = n.as_f64().unwrap_or(0.0);
                if let Some(min) = schema["minimum"].as_f64().filter(|m| x < *m) {
                    Self::add(out, Kind::Other, path, format!("Must be greater than or equal to {}", go_sprint(&json!(min))));
                }
                if let Some(max) = schema["maximum"].as_f64().filter(|m| x > *m) {
                    Self::add(out, Kind::Other, path, format!("Must be less than or equal to {}", go_sprint(&json!(max))));
                }
            }
            Value::Array(items) => {
                if schema["uniqueItems"] == json!(true) {
                    let mut seen: Vec<(usize, &Value)> = Vec::new();
                    for (j, v) in items.iter().enumerate() {
                        if let Some((i, _)) = seen.iter().rev().find(|(_, w)| json_equal(w, v)) {
                            Self::add(out, Kind::Other, path, format!("array items[{},{}] must be unique", i, j));
                        }
                        seen.push((j, v));
                    }
                }
                if let Some(item_schema) = schema.get("items").filter(|s| s.is_object()) {
                    for (i, v) in items.iter().enumerate() {
                        path.push(i.to_string());
                        self.validate(item_schema, v, out, path);
                        path.pop();
                    }
                }
            }
            Value::Object(m) => {
                for req in schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    if !m.contains_key(req) {
                        Self::add(out, Kind::Other, path, format!("{} is required", req));
                    }
                }
                let props = schema["properties"].as_object();
                let patterns: Vec<(&'static String, &'static Value)> = schema["patternProperties"].as_object().into_iter().flatten().collect();
                for (k, v) in m {
                    let declared = props.is_some_and(|p| p.contains_key(k));
                    let mut matched = false;
                    for (pat, sub) in &patterns {
                        if self.regex(pat).is_match(k) {
                            matched = true;
                            path.push(k.clone());
                            self.validate(sub, v, out, path);
                            path.pop();
                        }
                    }
                    if !declared && !matched {
                        match &schema["additionalProperties"] {
                            Value::Bool(false) => Self::add(out, Kind::Other, path, format!("Additional property {} is not allowed", k)),
                            extra @ Value::Object(_) => {
                                path.push(k.clone());
                                let r = self.sub(extra, v, path);
                                path.pop();
                                out.errors.extend(r.errors);
                            }
                            _ => {}
                        }
                    }
                }
                for (k, sub) in props.into_iter().flatten() {
                    if let Some(v) = m.get(k) {
                        path.push(k.clone());
                        self.validate(sub, v, out, path);
                        path.pop();
                    }
                }
            }
            _ => {}
        }
        if let Some(allowed) = schema["enum"].as_array() {
            if !allowed.iter().any(|a| json_equal(a, node)) {
                let list: Vec<String> = allowed.iter().map(|a| serde_json::to_string(a).unwrap_or_default()).collect();
                Self::add(out, Kind::Other, path, format!("must be one of the following: {}", list.join(", ")));
            }
        }
        out.score += 1;
    }

    fn combinators(&mut self, schema: &'static Value, node: &Value, out: &mut Outcome, path: &mut Vec<String>) {
        for (key, kind, text) in [("anyOf", Kind::AnyOf, "Must validate at least one schema (anyOf)"), ("oneOf", Kind::OneOf, "Must validate one and only one schema (oneOf)")] {
            let Some(alternatives) = schema[key].as_array().filter(|a| !a.is_empty()) else { continue };
            let mut valid = 0;
            let mut best: Option<Outcome> = None;
            for alt in alternatives {
                let r = self.sub(alt, node, path);
                if r.errors.is_empty() {
                    valid += 1;
                    if kind == Kind::AnyOf {
                        break;
                    }
                } else if valid == 0 && best.as_ref().is_none_or(|b| r.score > b.score) {
                    best = Some(r);
                }
            }
            let failed = if kind == Kind::AnyOf { valid == 0 } else { valid != 1 };
            if failed {
                Self::add(out, kind, path, text.into());
                if valid == 0 {
                    if let Some(b) = best {
                        out.errors.extend(b.errors);
                    }
                }
            }
        }
    }
}

fn specificity(e: &Error) -> usize {
    e.field.split('.').count()
}

fn most_specific(errors: &[Error]) -> String {
    let mut m = 0;
    for (i, e) in errors.iter().enumerate() {
        let (s, best) = (specificity(e), specificity(&errors[m]));
        if s > best || (s == best && e.kind == Kind::InvalidType && errors[m].kind != Kind::InvalidType) {
            m = i;
        }
    }
    let parent = &errors[m];
    let child = (m + 1 < errors.len() && matches!(parent.kind, Kind::OneOf | Kind::AnyOf)).then(|| &errors[m + 1]);
    let description = match (parent.kind, child) {
        (Kind::InvalidType, _) => {
            let expected = parent.description.trim_start_matches("Invalid type. Expected: ").split(", given:").next().unwrap_or_default();
            format!("must be a {}", human_type(expected))
        }
        (Kind::OneOf | Kind::AnyOf, Some(c)) => c.description.clone(),
        _ => parent.description.clone(),
    };
    format!("{} {}", parent.field, description)
}

/// compose-go `schema.Validate`.
pub fn validate(dict: &Value) -> Result<()> {
    let mut v = Validator { root: schema(), regexes: HashMap::new() };
    let mut out = Outcome::default();
    v.validate(v.root, dict, &mut out, &mut Vec::new());
    if out.errors.is_empty() {
        return Ok(());
    }
    bail!("{}", most_specific(&out.errors))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(v: Value) -> String {
        validate(&v).unwrap_err().to_string()
    }

    #[test]
    fn messages_follow_compose_go_schema_errors() {
        assert_eq!(err(json!({"services": {"a": {"image": "x", "user": 1000}}})), "services.a.user must be a string");
        assert_eq!(err(json!({"services": {"a": {"image": "x", "bogus_field": 1}}})), "services.a Additional property bogus_field is not allowed");
        assert_eq!(err(json!({"bogus": 1, "services": {}})), "(root) Additional property bogus is not allowed");
        assert_eq!(err(json!({"services": {"a": {"image": "x", "ulimits": {"nofile": {"soft": 1}}}}})), "services.a.ulimits.nofile hard is required");
        assert_eq!(err(json!({"services": {"a": {"image": "x", "security_opt": ["s", "s"]}}})), "services.a.security_opt array items[0,1] must be unique");
        assert_eq!(err(json!({"services": {"a": {"image": "x", "oom_score_adj": 5000}}})), "services.a.oom_score_adj Must be less than or equal to 1000");
    }

    #[test]
    fn valid_projects_and_fast_docker_watch_extensions_pass() {
        validate(&json!({"name": "p", "x-a": 1, "services": {"a": {"image": "x", "ports": [80, "81:81", {"target": 82}], "environment": {"A": 5, "B": null}, "develop": {"watch": [{"path": "./s", "action": "sync", "target": "/s", "initial_sync": true, "include": ["*.go"]}]}}}})).unwrap();
    }
}

#[cfg(test)]
#[path = "bug_pbt/compose_schema_g9.rs"]
mod bug_pbt_g9;
