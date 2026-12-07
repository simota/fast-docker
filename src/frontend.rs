use crate::build::{self, Instruction};
use anyhow::{bail, Result};
use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub const LANGUAGE: &str = "Dockerfile";

pub struct Warning {
    pub rule: &'static str,
    pub description: &'static str,
    pub url: &'static str,
    pub detail: String,
    pub start: usize,
    pub end: usize,
}

struct Rule {
    name: &'static str,
    description: &'static str,
    url: &'static str,
}

const STAGE_NAME_CASING: Rule = Rule { name: "StageNameCasing", description: "Stage names should be lowercase", url: "https://docs.docker.com/go/dockerfile/rule/stage-name-casing/" };
const FROM_AS_CASING: Rule = Rule { name: "FromAsCasing", description: "The 'as' keyword should match the case of the 'from' keyword", url: "https://docs.docker.com/go/dockerfile/rule/from-as-casing/" };
const NO_EMPTY_CONTINUATION: Rule = Rule { name: "NoEmptyContinuation", description: "Empty continuation lines will become errors in a future release", url: "https://docs.docker.com/go/dockerfile/rule/no-empty-continuation/" };
const CONSISTENT_INSTRUCTION_CASING: Rule = Rule { name: "ConsistentInstructionCasing", description: "All commands within the Dockerfile should use the same casing (either upper or lower)", url: "https://docs.docker.com/go/dockerfile/rule/consistent-instruction-casing/" };
const DUPLICATE_STAGE_NAME: Rule = Rule { name: "DuplicateStageName", description: "Stage names should be unique", url: "https://docs.docker.com/go/dockerfile/rule/duplicate-stage-name/" };
const RESERVED_STAGE_NAME: Rule = Rule { name: "ReservedStageName", description: "Reserved words should not be used as stage names", url: "https://docs.docker.com/go/dockerfile/rule/reserved-stage-name/" };
const JSON_ARGS_RECOMMENDED: Rule = Rule { name: "JSONArgsRecommended", description: "JSON arguments recommended for ENTRYPOINT/CMD to prevent unintended behavior related to OS signals", url: "https://docs.docker.com/go/dockerfile/rule/json-args-recommended/" };
const MAINTAINER_DEPRECATED: Rule = Rule { name: "MaintainerDeprecated", description: "The MAINTAINER instruction is deprecated, use a label instead to define an image author", url: "https://docs.docker.com/go/dockerfile/rule/maintainer-deprecated/" };
const UNDEFINED_ARG_IN_FROM: Rule = Rule { name: "UndefinedArgInFrom", description: "FROM command must use declared ARGs", url: "https://docs.docker.com/go/dockerfile/rule/undefined-arg-in-from/" };
const WORKDIR_RELATIVE_PATH: Rule = Rule { name: "WorkdirRelativePath", description: "Relative workdir without an absolute workdir declared within the build can have unexpected results if the base image changes", url: "https://docs.docker.com/go/dockerfile/rule/workdir-relative-path/" };
const MULTIPLE_INSTRUCTIONS_DISALLOWED: Rule = Rule { name: "MultipleInstructionsDisallowed", description: "Multiple instructions of the same type should not be used in the same stage", url: "https://docs.docker.com/go/dockerfile/rule/multiple-instructions-disallowed/" };
const LEGACY_KEY_VALUE_FORMAT: Rule = Rule { name: "LegacyKeyValueFormat", description: "Legacy key/value format with whitespace separator should not be used", url: "https://docs.docker.com/go/dockerfile/rule/legacy-key-value-format/" };
const REDUNDANT_TARGET_PLATFORM: Rule = Rule { name: "RedundantTargetPlatform", description: "Setting platform to predefined $TARGETPLATFORM in FROM is redundant as this is the default behavior", url: "https://docs.docker.com/go/dockerfile/rule/redundant-target-platform/" };
const SECRETS_USED_IN_ARG_OR_ENV: Rule = Rule { name: "SecretsUsedInArgOrEnv", description: "Sensitive data should not be used in the ARG or ENV commands", url: "https://docs.docker.com/go/dockerfile/rule/secrets-used-in-arg-or-env/" };
const INVALID_DEFAULT_ARG_IN_FROM: Rule = Rule { name: "InvalidDefaultArgInFrom", description: "Default value for global ARG results in an empty or invalid base image name", url: "https://docs.docker.com/go/dockerfile/rule/invalid-default-arg-in-from/" };
const FROM_PLATFORM_FLAG_CONST_DISALLOWED: Rule = Rule { name: "FromPlatformFlagConstDisallowed", description: "FROM --platform flag should not use a constant value", url: "https://docs.docker.com/go/dockerfile/rule/from-platform-flag-const-disallowed/" };

#[derive(Default)]
pub struct CheckConfig {
    skip_all: bool,
    skip: BTreeSet<String>,
    pub error: bool,
}

pub fn check_config(src: &str, attrs: &BTreeMap<String, String>) -> Result<CheckConfig> {
    let spec = attrs.get("build-arg:BUILDKIT_DOCKERFILE_CHECK").cloned().or_else(|| build::parse_directives(src).get("check").cloned()).unwrap_or_default();
    let mut cfg = CheckConfig::default();
    for part in spec.split(';').map(|p| p.trim()).filter(|p| !p.is_empty()) {
        let Some((k, v)) = part.split_once('=') else { bail!("invalid check option {:?}", part) };
        match k.trim() {
            "skip" if v.trim() == "all" => cfg.skip_all = true,
            "skip" => cfg.skip.extend(v.split(',').map(|r| r.trim().to_string())),
            "error" => cfg.error = v.trim().parse().map_err(|_| anyhow::anyhow!("invalid check option {:?}", part))?,
            "experimental" => {}
            _ => bail!("invalid check option {:?}", part),
        }
    }
    Ok(cfg)
}

struct Linter<'a> {
    cfg: &'a CheckConfig,
    out: Vec<Warning>,
}

impl Linter<'_> {
    fn run(&mut self, rule: &Rule, ins: &Instruction, detail: String) {
        self.run_at(rule, ins.start, ins.end, detail);
    }

    fn run_at(&mut self, rule: &Rule, start: usize, end: usize, detail: String) {
        if self.cfg.skip_all || self.cfg.skip.contains(rule.name) {
            return;
        }
        self.out.push(Warning { rule: rule.name, description: rule.description, url: rule.url, detail, start, end });
    }
}

fn self_consistent(s: &str) -> bool {
    s == s.to_lowercase() || s == s.to_uppercase()
}

fn is_secret_key(key: &str) -> bool {
    const DENY: &[&str] = &["apikey", "auth", "credential", "credentials", "key", "password", "pword", "passwd", "secret", "token"];
    let parts: Vec<String> = key.split('_').map(|p| p.to_lowercase()).collect();
    parts.iter().any(|p| DENY.contains(&p.as_str())) && !parts.iter().any(|p| p == "public")
}

fn kv_keys(args: &str) -> Vec<(String, bool)> {
    let words = build::split_words(args);
    match words.first() {
        Some(w) if !w.contains('=') => vec![(w.clone(), true)],
        _ => words.iter().map(|w| (w.split_once('=').map(|(k, _)| k).unwrap_or(w).to_string(), false)).collect(),
    }
}

fn vars_in(s: &str) -> Vec<String> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' {
            i += 2;
            continue;
        }
        if b[i] == b'$' && i + 1 < b.len() {
            let (start, braced) = if b[i + 1] == b'{' { (i + 2, true) } else { (i + 1, false) };
            let mut j = start;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            if j > start {
                out.push(s[start..j].to_string());
            }
            i = if braced { s[j..].find('}').map(|k| j + k + 1).unwrap_or(j) } else { j };
            continue;
        }
        i += 1;
    }
    out
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push((prev[j] + (ca != *cb) as usize).min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

fn suggest(name: &str, keys: &[String]) -> String {
    keys.iter()
        .filter_map(|k| {
            let d = if k.eq_ignore_ascii_case(name) { 0 } else { levenshtein(&k.to_lowercase(), &name.to_lowercase()) };
            (d <= 2 && d < name.len().max(1)).then_some((d, k.clone()))
        })
        .min()
        .map(|(_, k)| k)
        .unwrap_or_default()
}

const PLATFORM_ARGS: &[&str] = &["TARGETPLATFORM", "TARGETOS", "TARGETARCH", "TARGETVARIANT", "BUILDPLATFORM", "BUILDOS", "BUILDARCH", "BUILDVARIANT"];

pub fn lint(src: &str, cfg: &CheckConfig) -> Result<Vec<Warning>> {
    let instrs = build::parse_dockerfile(src)?;
    let mut l = Linter { cfg, out: Vec::new() };
    let first_from = instrs.iter().position(|i| i.cmd == "FROM").unwrap_or(instrs.len());
    let mut global_args: Vec<(String, Option<String>)> = Vec::new();
    for ins in &instrs[..first_from] {
        if ins.cmd == "ARG" {
            for w in build::split_words(&ins.args) {
                let (k, v) = match w.split_once('=') {
                    Some((k, v)) => (k.to_string(), Some(v.to_string())),
                    None => (w.clone(), None),
                };
                global_args.push((k, v));
            }
        }
    }
    let (mut lower, mut upper) = (0, 0);
    for ins in &instrs[first_from..] {
        if self_consistent(&ins.keyword) {
            if ins.keyword == ins.keyword.to_lowercase() {
                lower += 1;
            } else {
                upper += 1;
            }
        }
    }
    let majority_lower = lower > upper;
    let mut stage_names: BTreeSet<String> = BTreeSet::new();
    let mut stage_workdir: HashMap<String, bool> = HashMap::new();
    let mut cur_stage = String::new();
    let mut workdir_set = false;
    let mut shell_set = false;
    let mut used: HashMap<&str, (usize, usize)> = HashMap::new();
    for (idx, ins) in instrs.iter().enumerate() {
        if ins.empty_continuation {
            l.run(&NO_EMPTY_CONTINUATION, ins, "Empty continuation line".into());
        }
        if idx >= first_from {
            let correct = if majority_lower && ins.keyword.to_lowercase() != ins.keyword {
                "lowercase"
            } else if !majority_lower && ins.keyword.to_uppercase() != ins.keyword {
                "uppercase"
            } else {
                ""
            };
            if !correct.is_empty() {
                l.run(&CONSISTENT_INSTRUCTION_CASING, ins, format!("Command '{}' should match the case of the command majority ({})", ins.keyword, correct));
            }
        }
        match ins.cmd.as_str() {
            "FROM" => {
                let words = build::split_words(&ins.args);
                if words.len() >= 3 {
                    let name = &words[2];
                    if *name != name.to_lowercase() {
                        l.run(&STAGE_NAME_CASING, ins, format!("Stage name '{}' should be lowercase", name));
                    }
                    let kw = &ins.keyword;
                    let from_lower = *kw == kw.to_lowercase();
                    let from_upper = *kw == kw.to_uppercase();
                    let as_ok = if from_lower { words[1] == words[1].to_lowercase() } else if from_upper { words[1] == words[1].to_uppercase() } else { true };
                    if !as_ok {
                        l.run(&FROM_AS_CASING, ins, format!("'{}' and '{}' keywords' casing do not match", words[1], kw));
                    }
                }
                let base = words.first().cloned().unwrap_or_default();
                let name = if words.len() >= 3 { words[2].to_lowercase() } else { String::new() };
                if !name.is_empty() {
                    if name == "context" || name == "scratch" {
                        l.run(&RESERVED_STAGE_NAME, ins, format!("Stage name should not use the same name as reserved stage {:?}", name));
                    }
                    if !stage_names.insert(name.clone()) {
                        l.run(&DUPLICATE_STAGE_NAME, ins, format!("Duplicate stage name {:?}, stage names should be unique", name));
                    }
                }
                let keys: Vec<String> = global_args.iter().map(|(k, _)| k.clone()).collect();
                let platform = ins.flags.iter().find(|(k, _)| k == "platform").map(|(_, v)| v.clone());
                let mut undefined = BTreeSet::new();
                for v in vars_in(&base).into_iter().chain(platform.as_deref().map(vars_in).unwrap_or_default()) {
                    if !keys.contains(&v) && !PLATFORM_ARGS.contains(&v.as_str()) {
                        undefined.insert(v);
                    }
                }
                for v in undefined {
                    let s = suggest(&v, &keys);
                    let mut msg = format!("FROM argument '{}' is not declared", v);
                    if !s.is_empty() {
                        msg.push_str(&format!(" (did you mean {}?)", s));
                    }
                    l.run(&UNDEFINED_ARG_IN_FROM, ins, msg);
                }
                if let Some(p) = &platform {
                    if p == "$TARGETPLATFORM" || p == "${TARGETPLATFORM}" {
                        l.run(&REDUNDANT_TARGET_PLATFORM, ins, format!("Setting platform to predefined {} in FROM is redundant as this is the default behavior", p));
                    } else if !p.contains('$') {
                        let parts: Vec<&str> = p.split('/').collect();
                        if parts.len() >= 2 && !parts[0].is_empty() && !parts[1].is_empty() && !name.contains(parts[0]) && !name.contains(parts[1]) {
                            l.run(&FROM_PLATFORM_FLAG_CONST_DISALLOWED, ins, format!("FROM --platform flag should not use constant value {:?}", p));
                        }
                    }
                }
                if vars_in(&base).iter().any(|v| keys.contains(v)) {
                    let defaults: HashMap<String, String> = global_args.iter().map(|(k, v)| (k.clone(), v.clone().unwrap_or_default())).collect();
                    let expanded = build::expand(&base, &defaults);
                    if expanded.is_empty() || expanded.ends_with(':') || expanded.ends_with('@') || expanded.starts_with(':') {
                        l.run(&INVALID_DEFAULT_ARG_IN_FROM, ins, format!("Default value for ARG {} results in empty or invalid base image name", base));
                    }
                }
                workdir_set = stage_workdir.get(&base.to_lowercase()).copied().unwrap_or(false);
                cur_stage = name;
                shell_set = false;
                used.clear();
            }
            "MAINTAINER" => l.run(&MAINTAINER_DEPRECATED, ins, "Maintainer instruction is deprecated in favor of using label".into()),
            "ENV" | "LABEL" => {
                let keys = kv_keys(&ins.args);
                if keys.iter().any(|(_, legacy)| *legacy) {
                    l.run(&LEGACY_KEY_VALUE_FORMAT, ins, format!("\"{} key=value\" should be used instead of legacy \"{} key value\" format", ins.keyword, ins.keyword));
                }
                if ins.cmd == "ENV" {
                    for (k, _) in keys {
                        if is_secret_key(&k) {
                            l.run(&SECRETS_USED_IN_ARG_OR_ENV, ins, format!("Do not use ARG or ENV instructions for sensitive data (ENV {:?})", k));
                        }
                    }
                }
            }
            "ARG" if idx > first_from => {
                for w in build::split_words(&ins.args) {
                    let k = w.split_once('=').map(|(k, _)| k.to_string()).unwrap_or(w);
                    if is_secret_key(&k) {
                        l.run(&SECRETS_USED_IN_ARG_OR_ENV, ins, format!("Do not use ARG or ENV instructions for sensitive data (ARG {:?})", k));
                    }
                }
            }
            "WORKDIR" => {
                if !workdir_set && !ins.args.trim().starts_with('/') {
                    l.run(&WORKDIR_RELATIVE_PATH, ins, format!("Relative workdir {:?} can have unexpected results if the base image changes", ins.args.trim()));
                }
                workdir_set = true;
            }
            "SHELL" => shell_set = true,
            "CMD" | "ENTRYPOINT" | "HEALTHCHECK" => {
                if ins.cmd != "HEALTHCHECK" && !ins.args.trim_start().starts_with('[') && !shell_set {
                    l.run(&JSON_ARGS_RECOMMENDED, ins, format!("JSON arguments recommended for {} to prevent unintended behavior related to OS signals", ins.keyword));
                }
                let key: &str = match ins.cmd.as_str() {
                    "CMD" => "CMD",
                    "ENTRYPOINT" => "ENTRYPOINT",
                    _ => "HEALTHCHECK",
                };
                if let Some((s, e)) = used.insert(key, (ins.start, ins.end)) {
                    l.run_at(&MULTIPLE_INSTRUCTIONS_DISALLOWED, s, e, format!("Multiple {} instructions should not be used in the same stage because only the last one will be used", ins.keyword));
                }
            }
            _ => {}
        }
        if !cur_stage.is_empty() {
            stage_workdir.insert(cur_stage.clone(), workdir_set);
        }
    }
    Ok(l.out)
}

fn location(start: usize, end: usize) -> Value {
    json!({"ranges": [{"start": {"line": start}, "end": {"line": end}}]})
}

fn source_info(df_name: &str, src: &str) -> Value {
    json!({"filename": df_name, "data": base64::engine::general_purpose::STANDARD.encode(src), "language": LANGUAGE})
}

struct Stage {
    name: String,
    orig_name: String,
    base: String,
    platform: String,
    description: String,
    start: usize,
    end: usize,
    body: Vec<Instruction>,
}

fn description(comments: &[String], name: &str) -> String {
    if name.is_empty() {
        return String::new();
    }
    comments.iter().find_map(|c| c.strip_prefix(&format!("{} ", name)).map(String::from)).unwrap_or_default()
}

fn stages(instrs: &[Instruction]) -> (Vec<Instruction>, Vec<Stage>) {
    let mut globals = Vec::new();
    let mut out: Vec<Stage> = Vec::new();
    for ins in instrs {
        if ins.cmd == "FROM" {
            let words = build::split_words(&ins.args);
            let orig = if words.len() >= 3 { words[2].clone() } else { String::new() };
            out.push(Stage {
                name: orig.to_lowercase(),
                description: description(&ins.comments, &orig.to_lowercase()),
                orig_name: orig,
                base: words.first().cloned().unwrap_or_default(),
                platform: ins.flags.iter().find(|(k, _)| k == "platform").map(|(_, v)| v.clone()).unwrap_or_default(),
                start: ins.start,
                end: ins.end,
                body: Vec::new(),
            });
        } else if let Some(s) = out.last_mut() {
            s.body.push(ins.clone());
        } else {
            globals.push(ins.clone());
        }
    }
    (globals, out)
}

fn mount_specs(ins: &Instruction) -> Vec<Vec<(String, String)>> {
    ins.flags
        .iter()
        .filter(|(k, _)| k == "mount")
        .map(|(_, v)| v.split(',').map(|kv| kv.split_once('=').map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).unwrap_or((kv.trim().to_string(), "true".into()))).collect())
        .collect()
}

fn stage_deps(st: &Stage, all: &[Stage]) -> Vec<usize> {
    let mut refs: Vec<String> = vec![st.base.to_lowercase()];
    for ins in &st.body {
        for (k, v) in &ins.flags {
            if k == "from" {
                refs.push(v.to_lowercase());
            }
        }
        for m in mount_specs(ins) {
            if let Some((_, v)) = m.iter().find(|(k, _)| k == "from") {
                refs.push(v.to_lowercase());
            }
        }
    }
    let mut out = Vec::new();
    for r in refs {
        if let Some(i) = all.iter().position(|s| !s.name.is_empty() && s.name == r) {
            out.push(i);
        } else if let Ok(n) = r.parse::<usize>() {
            if n < all.len() {
                out.push(n);
            }
        }
    }
    out
}

fn outline(src: &str, attrs: &BTreeMap<String, String>) -> Result<Value> {
    let instrs = build::parse_dockerfile(src)?;
    let (globals, all) = stages(&instrs);
    if all.is_empty() {
        bail!("the Dockerfile cannot be empty");
    }
    let target = attrs.get("target").filter(|t| !t.is_empty()).map(|t| t.to_lowercase());
    let ti = match &target {
        Some(t) => all.iter().position(|s| &s.name == t).ok_or_else(|| anyhow::anyhow!("target stage {:?} could not be found", t))?,
        None => all.len() - 1,
    };
    let mut order = Vec::new();
    let mut stack = vec![ti];
    while let Some(i) = stack.pop() {
        if order.contains(&i) {
            continue;
        }
        order.push(i);
        stack.extend(stage_deps(&all[i], &all));
    }
    order.sort();
    let overrides: HashMap<String, String> = attrs.iter().filter_map(|(k, v)| k.strip_prefix("build-arg:").map(|k| (k.to_string(), v.clone()))).collect();
    let mut args: Vec<Value> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push_arg = |ins: &Instruction, args: &mut Vec<Value>| {
        for w in build::split_words(&ins.args) {
            let (k, v) = match w.split_once('=') {
                Some((k, v)) => (k.to_string(), v.to_string()),
                None => (w.clone(), String::new()),
            };
            if !seen.insert(k.clone()) {
                continue;
            }
            let mut a = Map::new();
            a.insert("name".into(), json!(k));
            let d = description(&ins.comments, &k);
            if !d.is_empty() {
                a.insert("description".into(), json!(d));
            }
            let val = overrides.get(&k).cloned().unwrap_or(v);
            if !val.is_empty() {
                a.insert("value".into(), json!(val));
            }
            a.insert("location".into(), location(ins.start, ins.end));
            args.push(Value::Object(a));
        }
    };
    let used_globals: BTreeSet<String> = order.iter().flat_map(|i| vars_in(&all[*i].base).into_iter().chain(vars_in(&all[*i].platform))).chain(order.iter().flat_map(|i| all[*i].body.iter().filter(|b| b.cmd == "ARG").flat_map(|b| build::split_words(&b.args).into_iter().map(|w| w.split('=').next().unwrap_or_default().to_string())))).collect();
    for g in globals.iter().filter(|g| g.cmd == "ARG") {
        if build::split_words(&g.args).iter().any(|w| used_globals.contains(w.split('=').next().unwrap_or_default())) {
            push_arg(g, &mut args);
        }
    }
    let (mut secrets, mut ssh, mut cache) = (Vec::new(), Vec::new(), Vec::new());
    for i in &order {
        for ins in &all[*i].body {
            if ins.cmd == "ARG" {
                push_arg(ins, &mut args);
            }
            if ins.cmd != "RUN" {
                continue;
            }
            for m in mount_specs(ins) {
                let get = |k: &str| m.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
                let required = get("required").map(|r| r == "true").unwrap_or(false);
                match get("type").as_deref() {
                    Some("secret") => {
                        let id = get("id").or_else(|| get("target").or(get("dst")).and_then(|t| t.rsplit('/').next().map(String::from))).unwrap_or_default();
                        let mut o = json!({"name": id, "location": location(ins.start, ins.end)});
                        if required {
                            o["required"] = json!(true);
                        }
                        secrets.push(o);
                    }
                    Some("ssh") => {
                        let mut o = json!({"name": get("id").unwrap_or_else(|| "default".into()), "location": location(ins.start, ins.end)});
                        if required {
                            o["required"] = json!(true);
                        }
                        ssh.push(o);
                    }
                    Some("cache") => {
                        let id = get("id").or_else(|| get("target").or(get("dst")).or(get("destination"))).unwrap_or_default();
                        cache.push(json!({"ID": id, "location": location(ins.start, ins.end)}));
                    }
                    _ => {}
                }
            }
        }
    }
    let st = &all[ti];
    let mut o = Map::new();
    if !st.orig_name.is_empty() {
        o.insert("name".into(), json!(st.orig_name));
    }
    if !st.description.is_empty() {
        o.insert("description".into(), json!(st.description));
    }
    for (k, v) in [("args", args), ("secrets", secrets), ("ssh", ssh), ("cache", cache)] {
        if !v.is_empty() {
            o.insert(k.into(), Value::Array(v));
        }
    }
    o.insert("sources".into(), json!([base64::engine::general_purpose::STANDARD.encode(src)]));
    Ok(Value::Object(o))
}

fn targets(src: &str) -> Result<Value> {
    let instrs = build::parse_dockerfile(src)?;
    let (_, all) = stages(&instrs);
    let n = all.len();
    let list: Vec<Value> = all
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let mut t = Map::new();
            if !s.orig_name.is_empty() {
                t.insert("name".into(), json!(s.orig_name));
            }
            if i + 1 == n {
                t.insert("default".into(), json!(true));
            }
            if !s.description.is_empty() {
                t.insert("description".into(), json!(s.description));
            }
            if !s.base.is_empty() {
                t.insert("base".into(), json!(s.base));
            }
            if !s.platform.is_empty() {
                t.insert("platform".into(), json!(s.platform));
            }
            t.insert("location".into(), location(s.start, s.end));
            Value::Object(t)
        })
        .collect();
    Ok(json!({"targets": list, "sources": [base64::engine::general_purpose::STANDARD.encode(src)]}))
}

fn table(rows: &[Vec<String>], pad: usize) -> String {
    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let widths: Vec<usize> = (0..cols).map(|c| rows.iter().filter_map(|r| r.get(c)).map(|s| s.len()).max().unwrap_or(0)).collect();
    let mut out = String::new();
    for r in rows {
        let mut line = String::new();
        for (c, cell) in r.iter().enumerate() {
            if c + 1 == r.len() {
                line.push_str(cell);
            } else {
                line.push_str(&format!("{:w$}", cell, w = widths[c] + pad));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

pub fn warning_short(w: &Warning) -> String {
    format!("{}: {} (line {})", w.rule, w.detail, w.start)
}

pub fn subrequest(name: &str, df_name: &str, src: &str, attrs: &BTreeMap<String, String>) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut meta = BTreeMap::new();
    let (value, text, status) = match name {
        "frontend.outline" => {
            let o = outline(src, attrs)?;
            let mut txt = String::new();
            if let Some(n) = o.get("name").and_then(|n| n.as_str()) {
                txt.push_str(&table(&[vec!["TARGET:".into(), n.into()]], 1));
                txt.push('\n');
            }
            if let Some(a) = o.get("args").and_then(|a| a.as_array()) {
                let mut rows = vec![vec!["BUILD ARG".to_string(), "VALUE".into(), "DESCRIPTION".into()]];
                for x in a {
                    rows.push(["name", "value", "description"].iter().map(|k| x.get(*k).and_then(|v| v.as_str()).unwrap_or_default().to_string()).collect());
                }
                txt.push_str(&table(&rows, 3));
                txt.push('\n');
            }
            (o, txt, None)
        }
        "frontend.targets" => {
            let t = targets(src)?;
            let mut rows = vec![vec!["TARGET".to_string(), "DESCRIPTION".into()]];
            for x in t["targets"].as_array().cloned().unwrap_or_default() {
                let n = x.get("name").and_then(|v| v.as_str()).unwrap_or_default().to_string();
                let d = x.get("default").and_then(|v| v.as_bool()).unwrap_or(false);
                let name = match (n.is_empty(), d) {
                    (true, true) => "(default)".to_string(),
                    (false, true) => format!("{} (default)", n),
                    _ => n,
                };
                rows.push(vec![name, x.get("description").and_then(|v| v.as_str()).unwrap_or_default().to_string()]);
            }
            (t, table(&rows, 1), None)
        }
        "frontend.lint" => {
            let cfg = check_config(src, attrs)?;
            let ws = lint(src, &cfg)?;
            let warnings: Vec<Value> = ws.iter().map(|w| json!({"ruleName": w.rule, "description": w.description, "url": w.url, "detail": w.detail, "location": location(w.start, w.end)})).collect();
            let txt = print_warnings(df_name, src, &ws);
            let status = if ws.is_empty() { 0 } else { 1 };
            (json!({"warnings": warnings, "sources": [source_info(df_name, src)]}), txt, Some(status))
        }
        "frontend.subrequests.describe" => {
            let d = json!([
                {"name": "frontend.outline", "version": "1.0.0", "type": "type.rpc", "description": "List all parameters current build target supports", "opts": [{"name": "target", "description": "Target build stage"}], "inputs": null, "metadata": [{"name": "result.json", "description": ""}, {"name": "result.txt", "description": ""}], "refs": null},
                {"name": "frontend.targets", "version": "1.0.0", "type": "type.rpc", "description": "List all targets current build supports", "opts": null, "inputs": null, "metadata": [{"name": "result.json", "description": ""}, {"name": "result.txt", "description": ""}], "refs": null},
                {"name": "frontend.lint", "version": "1.0.0", "type": "type.rpc", "description": "Lint a Dockerfile", "opts": null, "inputs": null, "metadata": [{"name": "result.json", "description": ""}, {"name": "result.txt", "description": ""}, {"name": "result.statuscode", "description": ""}], "refs": null}
            ]);
            let txt: String = d.as_array().unwrap().iter().map(|x| format!("{}\n", x["name"].as_str().unwrap_or_default())).collect();
            (d, txt, None)
        }
        other => bail!("unsupported request {}", other),
    };
    meta.insert("result.json".into(), serde_json::to_vec_pretty(&value)?);
    meta.insert("result.txt".into(), text.into_bytes());
    if let Some(s) = status {
        meta.insert("result.statuscode".into(), s.to_string().into_bytes());
    }
    meta.insert("version".into(), b"1.0.0".to_vec());
    Ok(meta)
}

pub fn print_source(out: &mut String, filename: &str, src: &str, start: usize, end: usize) {
    let lines: Vec<&str> = src.split('\n').collect();
    if start < 1 || start > lines.len() {
        return;
    }
    let end0 = end.max(start).min(lines.len());
    let (mut s, mut e) = (start, end0);
    let pad = if e == s { 4 } else { 2 };
    let mut p = 0;
    while p < pad {
        if s > 1 {
            s -= 1;
            p += 1;
        }
        if e != lines.len() {
            e += 1;
            p += 1;
        }
        p += 1;
    }
    out.push_str(&format!("{}:{}\n--------------------\n", filename, start));
    for i in s..=e {
        let pfx = if i >= start && i <= end0 { ">>>" } else { "   " };
        out.push_str(&format!(" {:>3} | {} {}\n", i, pfx, lines[i - 1]));
    }
    out.push_str("--------------------\n");
}

pub fn print_warnings(filename: &str, src: &str, ws: &[Warning]) -> String {
    let mut sorted: Vec<&Warning> = ws.iter().collect();
    sorted.sort_by_key(|w| w.start);
    let mut out = String::new();
    for w in sorted {
        out.push_str(&format!("\nWARNING: {} - {}\n{}\n", w.rule, w.url, w.detail));
        print_source(&mut out, filename, src, w.start, w.end);
    }
    out
}

pub fn cli_call(call: &str, context: &str, file: Option<&str>, target: Option<&str>, build_args: &[String]) -> Result<i32> {
    let df = match file {
        Some(f) if std::path::Path::new(f).is_absolute() || std::path::Path::new(f).exists() => std::path::PathBuf::from(f),
        Some(f) => std::path::Path::new(context).join(f),
        None => std::path::Path::new(context).join("Dockerfile"),
    };
    let src = std::fs::read_to_string(&df).map_err(|e| anyhow::anyhow!("failed to read dockerfile: {}: {}", df.display(), e))?;
    let filename = df.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| "Dockerfile".into());
    let mut attrs = BTreeMap::new();
    if let Some(t) = target {
        attrs.insert("target".to_string(), t.to_string());
    }
    for a in build_args {
        if let Some((k, v)) = a.split_once('=') {
            attrs.insert(format!("build-arg:{}", k), v.to_string());
        }
    }
    let name = match call {
        "check" | "lint" => "frontend.lint",
        "outline" => "frontend.outline",
        "targets" => "frontend.targets",
        "subrequests.describe" => "frontend.subrequests.describe",
        other => bail!("invalid call {:?}: supported values are build, check, outline, targets", other),
    };
    if name == "frontend.lint" {
        let ws = lint(&src, &check_config(&src, &attrs)?)?;
        if ws.is_empty() {
            println!("Check complete, no warnings found.");
            return Ok(0);
        }
        let n = if ws.len() == 1 { "1 warning has been found!".to_string() } else { format!("{} warnings have been found!", ws.len()) };
        print!("Check complete, {}\n{}", n, print_warnings(&filename, &src, &ws));
        return Ok(1);
    }
    let meta = subrequest(name, &filename, &src, &attrs)?;
    print!("{}", String::from_utf8_lossy(&meta["result.txt"]));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(src: &str) -> Vec<String> {
        lint(src, &check_config(src, &BTreeMap::new()).unwrap()).unwrap().iter().map(|w| format!("{}@{}", w.rule, w.start)).collect()
    }

    #[test]
    fn lint_rules() {
        let src = "FROM alpine as Build\nmaintainer me\nENV PASSWORD x\nWORKDIR app\nCMD echo a\nCMD [\"b\"]\nfrom build AS context\n";
        let r = rules(src);
        for want in ["StageNameCasing@1", "FromAsCasing@1", "MaintainerDeprecated@2", "LegacyKeyValueFormat@3", "SecretsUsedInArgOrEnv@3", "WorkdirRelativePath@4", "JSONArgsRecommended@5", "MultipleInstructionsDisallowed@5", "ReservedStageName@7", "ConsistentInstructionCasing@2", "ConsistentInstructionCasing@7"] {
            assert!(r.contains(&want.to_string()), "missing {} in {:?}", want, r);
        }
        assert!(rules("# check=skip=all\nFROM alpine AS X\n").is_empty());
    }

    #[test]
    fn undefined_arg_suggestion() {
        let ws = lint("ARG VERSION=1\nFROM alpine:$VERSON\n", &CheckConfig::default()).unwrap();
        assert_eq!(ws[0].detail, "FROM argument 'VERSON' is not declared (did you mean VERSION?)");
    }

    #[test]
    fn outline_and_targets() {
        let src = "ARG BASE=alpine\n# build compiles things\nFROM $BASE AS build\n# MODE selects the mode\nARG MODE=fast\nRUN --mount=type=secret,id=tok,required=true --mount=type=ssh true\nFROM build AS final\n";
        let o = outline(src, &BTreeMap::new()).unwrap();
        assert_eq!(o["name"], "final");
        let names: Vec<&str> = o["args"].as_array().unwrap().iter().map(|a| a["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["BASE", "MODE"]);
        assert_eq!(o["args"][1]["description"], "selects the mode");
        assert_eq!(o["secrets"][0]["name"], "tok");
        assert_eq!(o["ssh"][0]["name"], "default");
        let t = targets(src).unwrap();
        assert_eq!(t["targets"][0]["description"], "compiles things");
        assert_eq!(t["targets"][1]["default"], true);
    }
}
