//! Loading a compose project the way compose-go v2.4.7 does (loader/,
//! override/, transform/, paths/): per file interpolation, `extends`,
//! `!reset`, `include`, merge, unicity and canonical form; then defaults,
//! relative paths, environment, normalization, profiles and consistency.

use crate::compose_model::{self, go_quote, go_sprint, go_type_name, Fmt};
use crate::compose_yaml::{self, path_matches, path_string, Path, Resets};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub type Env = BTreeMap<String, String>;

#[derive(Clone)]
struct Opts {
    skip_extends: bool,
    skip_include: bool,
    skip_validation: bool,
    skip_defaults: bool,
    resolve_paths: bool,
    loader_dir: String,
    lookup: Env,
}

pub struct Model {
    pub dict: Value,
    pub enabled: BTreeSet<String>,
    pub env: Env,
}

pub fn load(files: &[String], working_dir: &str, env: &Env, name: &str, profiles: &[String]) -> Result<Model> {
    let opts = Opts { skip_extends: false, skip_include: false, skip_validation: false, skip_defaults: false, resolve_paths: true, loader_dir: working_dir.to_string(), lookup: env.clone() };
    let mut dict = load_yaml_model(working_dir, files, env, &opts, &[])?;
    if dict.as_object().is_none_or(|m| m.is_empty()) {
        bail!("empty compose file");
    }
    dict["name"] = json!(name);
    normalize(&mut dict, env);
    process_extensions(&mut dict, &mut Vec::new());
    let enabled: BTreeSet<String> = services(&dict).iter().filter(|(_, s)| has_profile(s, profiles)).map(|(k, _)| k.clone()).collect();
    check_consistency(&mut dict, &enabled)?;
    let mut model = Model { dict, enabled, env: env.clone() };
    model.resolve_services(&model.enabled.clone())?;
    Ok(model)
}

fn services(dict: &Value) -> Map<String, Value> {
    dict["services"].as_object().cloned().unwrap_or_default()
}

fn has_profile(service: &Value, profiles: &[String]) -> bool {
    let own: Vec<String> = service["profiles"].as_array().into_iter().flatten().map(go_sprint).collect();
    own.is_empty() || profiles.iter().any(|p| p == "*" || own.contains(p))
}

impl Model {
    /// `WithServicesEnvironmentResolved(true)` and
    /// `WithServicesLabelsResolved(true)` for `names`.
    fn resolve_services(&mut self, names: &BTreeSet<String>) -> Result<()> {
        for name in names {
            let Some(s) = self.dict["services"].get_mut(name.as_str()) else { continue };
            let declared = compose_model::mapping_with_equals(&s["environment"]);
            let declared: BTreeMap<String, Option<String>> = declared.into_iter().map(|(k, v)| {
                let v = v.or_else(|| self.env.get(&k).cloned());
                (k, v)
            }).collect();
            let mut environment: BTreeMap<String, Option<String>> = BTreeMap::new();
            for ef in s["env_file"].as_array().cloned().unwrap_or_default() {
                let (path, required) = match &ef {
                    Value::String(p) => (p.clone(), true),
                    o => (go_sprint(&o["path"]), o["required"].as_bool().unwrap_or(false)),
                };
                if std::fs::metadata(&path).is_err() {
                    if required {
                        bail!("env file {} not found: stat {}: no such file or directory", path, path);
                    }
                    continue;
                }
                let text = std::fs::read_to_string(&path).map_err(|e| anyhow!("open {}: {}", path, io_text(&e)))?;
                let known = environment.clone();
                let env = &self.env;
                let vars = crate::compose::parse_dotenv(&text, &|k| known.get(k).cloned().flatten().or_else(|| env.get(k).cloned()))?;
                for (k, v) in vars {
                    environment.insert(k, Some(v));
                }
            }
            environment.extend(declared);
            if s.get("environment").is_some() || !environment.is_empty() {
                s["environment"] = Value::Object(environment.into_iter().map(|(k, v)| (k, v.map(Value::String).unwrap_or(Value::Null))).collect());
            }
            if let Value::Object(m) = s {
                m.remove("env_file");
            }
            let mut labels: BTreeMap<String, String> = BTreeMap::new();
            for lf in s["label_file"].as_array().cloned().unwrap_or_default() {
                let path = go_sprint(&lf);
                let text = std::fs::read_to_string(&path).map_err(|_| anyhow!("label file {} not found: stat {}: no such file or directory", path, path))?;
                let known = labels.clone();
                for (k, v) in crate::compose::parse_dotenv(&text, &|k| known.get(k).cloned())? {
                    labels.insert(k, v);
                }
            }
            if !labels.is_empty() {
                for (k, v) in compose_model::mapping(&s["labels"]) {
                    labels.insert(k, v);
                }
                s["labels"] = json!(labels);
            }
            if let Value::Object(m) = s {
                m.remove("label_file");
            }
        }
        Ok(())
    }

    pub fn runtime_doc(&self) -> Result<Value> {
        Ok(compose_model::out_to_value(&compose_model::encode_project(&self.dict, Fmt::Json)?))
    }

    /// `docker compose config [--format json] [SERVICE...]`.
    pub fn config(&mut self, filter: &[String], profiles: &[String], fmt: Fmt) -> Result<String> {
        let mut enabled = self.enabled.clone();
        if !filter.is_empty() {
            let all = services(&self.dict);
            let mut profiles = profiles.to_vec();
            for name in filter {
                if !enabled.contains(name) {
                    if let Some(s) = all.get(name) {
                        profiles.extend(s["profiles"].as_array().into_iter().flatten().map(go_sprint));
                    }
                }
            }
            enabled = all.iter().filter(|(_, s)| has_profile(s, &profiles)).map(|(k, _)| k.clone()).collect();
            let newly: BTreeSet<String> = enabled.difference(&self.enabled).cloned().collect();
            self.resolve_services(&newly)?;
        }
        let mut dict = self.dict.clone();
        let all = services(&dict);
        let mut selected: BTreeSet<String> = enabled.clone();
        if !filter.is_empty() {
            selected = BTreeSet::new();
            select_with_dependencies(&all, &enabled, filter, &mut selected, &BTreeMap::new())?;
        }
        let mut kept = Map::new();
        for (name, mut s) in all {
            if !selected.contains(&name) {
                continue;
            }
            if !filter.is_empty() {
                if let Some(Value::Object(d)) = s.get_mut("depends_on") {
                    d.retain(|k, _| selected.contains(k));
                }
            }
            kept.insert(name, s);
        }
        dict["services"] = Value::Object(kept);
        without_unnecessary_resources(&mut dict);
        let mut names: BTreeMap<String, ()> = BTreeMap::new();
        for (name, s) in services(&dict) {
            if let Some(c) = s["container_name"].as_str().filter(|c| !c.is_empty()) {
                if names.contains_key(c) {
                    bail!("services.{}: container name {:?} is already in use by service {{}}\"", name, c);
                }
                names.insert(c.to_string(), ());
            }
        }
        let out = compose_model::encode_project(&dict, fmt)?;
        let text = match fmt {
            Fmt::Json => compose_model::to_go_json(&out),
            Fmt::Yaml => compose_yaml::to_yaml(&out),
        };
        Ok(text.replace('$', "$$"))
    }
}

fn select_with_dependencies(all: &Map<String, Value>, enabled: &BTreeSet<String>, names: &[String], seen: &mut BTreeSet<String>, deps: &BTreeMap<String, bool>) -> Result<()> {
    for n in names {
        if !enabled.contains(n) {
            if deps.get(n).is_none_or(|required| *required) {
                bail!("no such service: {}", n);
            }
            continue;
        }
        if !seen.insert(n.clone()) {
            continue;
        }
        let d: BTreeMap<String, bool> = all[n]["depends_on"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v["required"].as_bool().unwrap_or(true))).collect();
        if !d.is_empty() {
            let keys: Vec<String> = d.keys().cloned().collect();
            select_with_dependencies(all, enabled, &keys, seen, &d)?;
        }
    }
    Ok(())
}

fn without_unnecessary_resources(dict: &mut Value) {
    let mut need: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for s in services(dict).values() {
        need.entry("networks").or_default().extend(s["networks"].as_object().into_iter().flatten().map(|(k, _)| k.clone()));
        for v in s["volumes"].as_array().into_iter().flatten() {
            if v["type"] == "volume" && v["source"].as_str().is_some_and(|x| !x.is_empty()) {
                need.entry("volumes").or_default().insert(go_sprint(&v["source"]));
            }
        }
        for sec in s["secrets"].as_array().into_iter().flatten().chain(s["build"]["secrets"].as_array().into_iter().flatten()) {
            need.entry("secrets").or_default().insert(go_sprint(&sec["source"]));
        }
        for c in s["configs"].as_array().into_iter().flatten() {
            need.entry("configs").or_default().insert(go_sprint(&c["source"]));
        }
    }
    for key in ["networks", "volumes", "secrets", "configs"] {
        let wanted = need.remove(key).unwrap_or_default();
        let kept: Map<String, Value> = dict[key].as_object().into_iter().flatten().filter(|(k, _)| wanted.contains(*k)).map(|(k, v)| (k.clone(), v.clone())).collect();
        dict[key] = Value::Object(kept);
    }
}

fn io_text(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => "no such file or directory".into(),
        std::io::ErrorKind::PermissionDenied => "permission denied".into(),
        _ => e.to_string(),
    }
}

fn load_yaml_model(working_dir: &str, files: &[String], env: &Env, opts: &Opts, included: &[String]) -> Result<Value> {
    let mut dict = json!({});
    let tracker = Tracker::default();
    for f in files {
        dict = load_yaml_file(f, opts, working_dir, Some(env), &tracker, dict, included)?.0;
    }
    if !opts.skip_defaults {
        set_defaults(&mut dict, &mut Vec::new());
    }
    if !opts.skip_validation {
        validate(&dict, &mut Vec::new())?;
    }
    if opts.resolve_paths {
        resolve_relative_paths(&mut dict, working_dir)?;
    }
    resolve_environment(&mut dict, env);
    Ok(dict)
}

fn load_yaml_file(file: &str, opts: &Opts, working_dir: &str, env: Option<&Env>, tracker: &Tracker, mut dict: Value, included: &[String]) -> Result<(Value, Resets)> {
    let text = std::fs::read(file).map_err(|e| anyhow!("open {}: {}", file, io_text(&e)))?;
    let mut last = Resets::default();
    for (raw, resets) in compose_yaml::load_documents(&text)? {
        if !raw.is_object() {
            bail!("Top-level object must be a mapping");
        }
        let mut cfg = interpolate(raw, &mut Vec::new(), &opts.lookup)?;
        if !opts.skip_extends {
            apply_extends(file, &mut cfg, opts, tracker, std::slice::from_ref(&resets))?;
        }
        resets.apply(&mut dict);
        if !opts.skip_include {
            let mut inc = included.to_vec();
            inc.push(file.to_string());
            apply_include(working_dir, env, &mut cfg, opts, &inc)?;
        }
        dict = merge_yaml(dict, cfg, &mut Vec::new())?;
        enforce_unicity(&mut dict, &mut Vec::new())?;
        if !opts.skip_validation {
            check_unique_items(&dict, &mut Vec::new(), &mut Vec::new()).map_err(|e| anyhow!("validating {}: {}", file, e))?;
            if let Value::Object(m) = &mut dict {
                m.remove("version");
            }
        }
        dict = transform(dict, &mut Vec::new())?;
        omit_empty(&mut dict, &mut Vec::new());
        enforce_unicity(&mut dict, &mut Vec::new())?;
        last = resets;
    }
    Ok((dict, last))
}

const UNIQUE_ITEMS: &[&str] = &[
    "configs.*.labels",
    "include.[].env_file",
    "include.[].path",
    "networks.*.labels",
    "secrets.*.labels",
    "services.*.annotations",
    "services.*.build.additional_contexts",
    "services.*.build.args",
    "services.*.build.extra_hosts",
    "services.*.build.labels",
    "services.*.build.ssh",
    "services.*.cap_add",
    "services.*.cap_drop",
    "services.*.depends_on",
    "services.*.deploy.labels",
    "services.*.deploy.resources.reservations.devices.[].capabilities",
    "services.*.deploy.resources.reservations.devices.[].device_ids",
    "services.*.deploy.resources.reservations.devices.[].options",
    "services.*.develop.watch.[].exec.environment",
    "services.*.device_cgroup_rules",
    "services.*.dns",
    "services.*.dns_opt",
    "services.*.dns_search",
    "services.*.environment",
    "services.*.expose",
    "services.*.external_links",
    "services.*.extra_hosts",
    "services.*.gpus.[].capabilities",
    "services.*.gpus.[].device_ids",
    "services.*.gpus.[].options",
    "services.*.group_add",
    "services.*.labels",
    "services.*.links",
    "services.*.networks",
    "services.*.networks.*.aliases",
    "services.*.networks.*.link_local_ips",
    "services.*.ports",
    "services.*.post_start.[].environment",
    "services.*.pre_stop.[].environment",
    "services.*.profiles",
    "services.*.security_opt",
    "services.*.sysctls",
    "services.*.tmpfs",
    "services.*.volumes",
    "services.*.volumes_from",
    "volumes.*.labels",
];

/// The `uniqueItems` constraints of compose-go's compose-spec.json schema.
fn check_unique_items(v: &Value, pattern: &mut Path, shown: &mut Path) -> Result<()> {
    match v {
        Value::Object(m) => {
            for (k, e) in m {
                pattern.push(k.clone());
                shown.push(k.clone());
                let r = check_unique_items(e, pattern, shown);
                pattern.pop();
                shown.pop();
                r?;
            }
        }
        Value::Array(a) => {
            if UNIQUE_ITEMS.iter().any(|p| path_matches(pattern, p)) {
                for i in 0..a.len() {
                    if let Some(j) = (i + 1..a.len()).find(|&j| a[i] == a[j]) {
                        bail!("{} array items[{},{}] must be unique", path_string(shown), i, j);
                    }
                }
            }
            for (i, e) in a.iter().enumerate() {
                pattern.push("[]".into());
                shown.push(i.to_string());
                let r = check_unique_items(e, pattern, shown);
                pattern.pop();
                shown.pop();
                r?;
            }
        }
        _ => {}
    }
    Ok(())
}

type Cast = fn(&str) -> Result<Value>;

fn cast_int(s: &str) -> Result<Value> {
    s.parse::<i64>().map(Value::from).map_err(|_| anyhow!("strconv.Atoi: parsing {}: invalid syntax", go_quote(s)))
}

fn cast_int64(s: &str) -> Result<Value> {
    s.parse::<i64>().map(Value::from).map_err(|_| anyhow!("strconv.ParseInt: parsing {}: invalid syntax", go_quote(s)))
}

fn finite(x: f64, s: &str) -> Result<Value> {
    serde_json::Number::from_f64(x).map(Value::Number).ok_or_else(|| anyhow!("strconv.ParseFloat: parsing {}: invalid syntax", go_quote(s)))
}

fn cast_float(s: &str) -> Result<Value> {
    let x: f64 = s.parse().map_err(|_| anyhow!("strconv.ParseFloat: parsing {}: invalid syntax", go_quote(s)))?;
    finite(x, s)
}

fn cast_float32(s: &str) -> Result<Value> {
    let x: f32 = s.parse().map_err(|_| anyhow!("strconv.ParseFloat: parsing {}: invalid syntax", go_quote(s)))?;
    finite(compose_model::go_json_float(x as f64, true).parse().unwrap_or(0.0), s)
}

fn cast_bool(s: &str) -> Result<Value> {
    compose_model::to_boolean(s).map(Value::Bool)
}

const CASTS: &[(&str, Cast)] = &[
    ("services.*.configs.[].mode", cast_int),
    ("services.*.cpu_count", cast_int64),
    ("services.*.cpu_percent", cast_float),
    ("services.*.cpu_period", cast_int64),
    ("services.*.cpu_quota", cast_int64),
    ("services.*.cpu_rt_period", cast_int64),
    ("services.*.cpu_rt_runtime", cast_int64),
    ("services.*.cpus", cast_float32),
    ("services.*.cpu_shares", cast_int64),
    ("services.*.init", cast_bool),
    ("services.*.deploy.replicas", cast_int),
    ("services.*.deploy.update_config.parallelism", cast_int),
    ("services.*.deploy.update_config.max_failure_ratio", cast_float),
    ("services.*.deploy.rollback_config.parallelism", cast_int),
    ("services.*.deploy.rollback_config.max_failure_ratio", cast_float),
    ("services.*.deploy.restart_policy.max_attempts", cast_int),
    ("services.*.deploy.placement.max_replicas_per_node", cast_int),
    ("services.*.healthcheck.retries", cast_int),
    ("services.*.healthcheck.disable", cast_bool),
    ("services.*.oom_kill_disable", cast_bool),
    ("services.*.oom_score_adj", cast_int64),
    ("services.*.pids_limit", cast_int64),
    ("services.*.ports.[].target", cast_int),
    ("services.*.privileged", cast_bool),
    ("services.*.read_only", cast_bool),
    ("services.*.scale", cast_int),
    ("services.*.secrets.[].mode", cast_int),
    ("services.*.stdin_open", cast_bool),
    ("services.*.tty", cast_bool),
    ("services.*.ulimits.*", cast_int),
    ("services.*.ulimits.*.hard", cast_int),
    ("services.*.ulimits.*.soft", cast_int),
    ("services.*.volumes.[].read_only", cast_bool),
    ("services.*.volumes.[].volume.nocopy", cast_bool),
    ("networks.*.external", cast_bool),
    ("networks.*.internal", cast_bool),
    ("networks.*.attachable", cast_bool),
    ("networks.*.enable_ipv6", cast_bool),
    ("volumes.*.external", cast_bool),
    ("secrets.*.external", cast_bool),
    ("configs.*.external", cast_bool),
];

fn interpolate(v: Value, path: &mut Path, env: &Env) -> Result<Value> {
    Ok(match v {
        Value::String(s) => {
            let out = crate::compose::interpolate(&s, &|n| env.get(n).cloned()).map_err(|e| {
                if e.to_string().starts_with("Invalid template") {
                    anyhow!("invalid interpolation format for {}.\nYou may need to escape any $ with another $.\n{}", path_string(path), s)
                } else {
                    anyhow!("error while interpolating {}: {}", path_string(path), e)
                }
            })?;
            match CASTS.iter().find(|(p, _)| path_matches(path, p)) {
                Some((_, cast)) => cast(&out).map_err(|e| anyhow!("error while interpolating {}: failed to cast to expected type: {}", path_string(path), e))?,
                None => Value::String(out),
            }
        }
        Value::Object(m) => {
            let mut out = Map::new();
            for (k, x) in m {
                path.push(k.clone());
                out.insert(k, interpolate(x, path, env)?);
                path.pop();
            }
            Value::Object(out)
        }
        Value::Array(a) => {
            path.push("[]".into());
            let out = a.into_iter().map(|x| interpolate(x, path, env)).collect::<Result<Vec<_>>>();
            path.pop();
            Value::Array(out?)
        }
        other => other,
    })
}

#[derive(Clone, Default)]
struct Tracker(Vec<(String, String)>);

impl Tracker {
    fn add(&self, file: &str, service: &str) -> Result<Tracker> {
        let item = (file.to_string(), service.to_string());
        if self.0.contains(&item) {
            let mut lines = vec!["Circular reference:".to_string(), format!("  {} in {}", self.0[0].1, self.0[0].0)];
            for (f, s) in self.0[1..].iter().chain(std::iter::once(&item)) {
                lines.push(format!("  extends {} in {}", s, f));
            }
            bail!("{}", lines.join("\n"));
        }
        let mut next = self.0.clone();
        next.push(item);
        Ok(Tracker(next))
    }
}

fn apply_extends(file: &str, dict: &mut Value, opts: &Opts, tracker: &Tracker, post: &[Resets]) -> Result<()> {
    let Some(services) = dict.get_mut("services") else { return Ok(()) };
    let Value::Object(services) = services else { bail!("services must be a mapping") };
    let names: Vec<String> = services.keys().cloned().collect();
    for name in names {
        let merged = apply_service_extends(file, &name, services, opts, tracker, post)?;
        services.insert(name, merged);
    }
    Ok(())
}

fn apply_service_extends(file: &str, name: &str, services: &mut Map<String, Value>, opts: &Opts, tracker: &Tracker, post: &[Resets]) -> Result<Value> {
    let s = services.get(name).cloned().unwrap_or(Value::Null);
    if s.is_null() {
        return Ok(Value::Null);
    }
    let Value::Object(service) = &s else { bail!("services.{} must be a mapping", name) };
    let Some(extends) = service.get("extends") else { return Ok(s) };
    let (reference, ext_file) = match extends {
        Value::Object(m) => (m.get("service").map(go_sprint).unwrap_or_default(), m.get("file").filter(|f| !f.is_null()).map(go_sprint)),
        other => (go_sprint(other), None),
    };
    let mut post = post.to_vec();
    let mut filename = file.to_string();
    let mut other: Option<Map<String, Value>> = None;
    match &ext_file {
        Some(ref_file) => {
            let (svcs, processor) = extends_base_from_file(name, &reference, file, ref_file, opts, tracker)?;
            post.push(processor);
            filename = ref_file.clone();
            other = Some(svcs);
        }
        None => {
            if !services.contains_key(&reference) {
                bail!("cannot extend service {:?} in {}: service {:?} not found", name, filename, reference);
            }
        }
    }
    let tracker = tracker.add(&filename, name)?;
    let base = match &mut other {
        Some(svcs) => apply_service_extends(file, &reference, svcs, opts, &tracker, &post)?,
        None => apply_service_extends(file, &reference, services, opts, &tracker, &post)?,
    };
    if base.is_null() {
        return Ok(s);
    }
    let mut wrapper = json!({"services": {name: base}});
    for p in &post {
        p.apply(&mut wrapper);
    }
    let mut source = wrapper["services"][name].take();
    if let Value::Object(m) = &mut source {
        m.remove("depends_on");
        m.remove("volumes_from");
    }
    let mut merged = merge_yaml(source, s.clone(), &mut vec!["services".into(), "x".into()])?;
    if let Value::Object(m) = &mut merged {
        m.remove("extends");
    }
    if other.is_none() {
        services.insert(name.to_string(), merged.clone());
    }
    Ok(merged)
}

fn extends_base_from_file(name: &str, reference: &str, path: &str, ref_path: &str, opts: &Opts, tracker: &Tracker) -> Result<(Map<String, Value>, Resets)> {
    let local = loader_abs(&opts.loader_dir, ref_path);
    let relworkingdir = loader_dir_of(&opts.loader_dir, ref_path);
    let mut ext = opts.clone();
    ext.loader_dir = go_dir(&local);
    ext.resolve_paths = false;
    ext.skip_include = true;
    ext.skip_extends = true;
    ext.skip_validation = true;
    ext.skip_defaults = true;
    let (mut source, processor) = load_yaml_file(&local, &ext, &relworkingdir, None, tracker, json!({}), &[])?;
    let Some(svcs) = source.get("services") else { bail!("cannot extend service {:?} in {}: no services section", name, local) };
    let Some(svcs) = svcs.as_object() else { bail!("cannot extend service {:?} in {}: services must be a mapping", name, local) };
    if !svcs.contains_key(reference) {
        bail!("cannot extend service {:?} in {}: service {:?} not found in {}", name, path, reference, ref_path);
    }
    resolve_relative_paths(&mut source, &relworkingdir)?;
    Ok((source["services"].as_object().cloned().unwrap_or_default(), processor))
}

fn string_list(v: &Value) -> Vec<String> {
    match v {
        Value::Null => Vec::new(),
        Value::Array(a) => a.iter().map(go_sprint).collect(),
        other => vec![go_sprint(other)],
    }
}

fn apply_include(working_dir: &str, env: Option<&Env>, cfg: &mut Value, opts: &Opts, included: &[String]) -> Result<()> {
    let Some(inc) = cfg.get("include").cloned() else { return Ok(()) };
    let list = match &inc {
        Value::Null => Vec::new(),
        Value::Array(a) => a.clone(),
        other => bail!("`include` must be a list, got {}", go_sprint(other)),
    };
    let empty = Env::new();
    let env = env.unwrap_or(&empty);
    for item in list {
        let (mut paths, mut project_dir, env_files) = match &item {
            Value::String(s) => (vec![s.clone()], String::new(), Vec::new()),
            o => (string_list(&o["path"]), o.get("project_directory").map(go_sprint).unwrap_or_default(), string_list(&o["env_file"])),
        };
        let mut relworkingdir = String::new();
        for i in 0..paths.len() {
            let path = loader_abs(&opts.loader_dir, &paths[i]);
            if i == 0 {
                if project_dir.is_empty() {
                    relworkingdir = loader_dir_of(&opts.loader_dir, &path);
                    project_dir = go_dir(&path);
                } else if !project_dir.starts_with('/') {
                    relworkingdir = loader_dir_of(&opts.loader_dir, &project_dir);
                    project_dir = go_join(working_dir, &project_dir);
                } else {
                    relworkingdir = project_dir.clone();
                }
                if included.contains(&path) {
                    let mut chain = included.to_vec();
                    chain.push(path.clone());
                    bail!("include cycle detected:\n{}\n include {}", chain[0], chain[1..].join("\n include "));
                }
            }
            paths[i] = path;
        }
        let env_files: Vec<String> = if env_files.is_empty() {
            let f = go_join(&project_dir, ".env");
            if std::fs::metadata(&f).is_ok_and(|m| m.is_file()) {
                vec![f]
            } else {
                Vec::new()
            }
        } else {
            let mut out = Vec::new();
            for f in env_files {
                let f = if f.starts_with('/') {
                    f
                } else {
                    let f = go_join(working_dir, &f);
                    let md = std::fs::metadata(&f).map_err(|e| anyhow!("stat {}: {}", f, io_text(&e)))?;
                    if md.is_dir() {
                        bail!("{} is not a file", f);
                    }
                    f
                };
                out.push(f);
            }
            out
        };
        let from_file = env_from_files(env, &env_files)?;
        let mut inc_env = env.clone();
        for (k, v) in from_file {
            inc_env.entry(k).or_insert(v);
        }
        let mut load_opts = opts.clone();
        load_opts.resolve_paths = true;
        load_opts.loader_dir = project_dir.clone();
        load_opts.lookup = inc_env.clone();
        let imported = load_yaml_model(&relworkingdir, &paths, &inc_env, &load_opts, included)?;
        import_resources(&imported, cfg)?;
    }
    if let Value::Object(m) = cfg {
        m.remove("include");
    }
    Ok(())
}

/// compose-go `dotenv.GetEnvFromFile`.
pub fn env_from_files(current: &Env, files: &[String]) -> Result<Env> {
    let mut out = Env::new();
    for f in files {
        let abs = if f.starts_with('/') { go_clean(f) } else { go_join(&std::env::current_dir()?.to_string_lossy(), f) };
        let md = std::fs::metadata(&abs).map_err(|_| anyhow!("Couldn't find env file: {}", abs))?;
        if md.is_dir() {
            bail!("{} is a directory", abs);
        }
        let text = std::fs::read_to_string(&abs).map_err(|_| anyhow!("Couldn't read env file: {}", abs))?;
        let known = out.clone();
        for (k, v) in crate::compose::parse_dotenv(&text, &|k| current.get(k).cloned().or_else(|| known.get(k).cloned()))? {
            out.insert(k, v);
        }
    }
    Ok(out)
}

fn import_resources(source: &Value, target: &mut Value) -> Result<()> {
    for key in ["services", "volumes", "networks", "secrets", "configs"] {
        let Some(from) = source.get(key).filter(|v| !v.is_null()) else { continue };
        let mut to = target.get(key).and_then(Value::as_object).cloned().unwrap_or_default();
        for (name, a) in from.as_object().into_iter().flatten() {
            if let Some(conflict) = to.get(name) {
                if conflict == a {
                    continue;
                }
                bail!("{}.{} conflicts with imported resource", key, name);
            }
            to.insert(name.clone(), a.clone());
        }
        target[key] = Value::Object(to);
    }
    Ok(())
}

type Merger = fn(Value, Value, &mut Path) -> Result<Value>;

const MERGE_SPECIALS: &[(&str, Merger)] = &[
    ("networks.*.ipam.config", merge_ipam_config),
    ("networks.*.labels", merge_to_sequence),
    ("volumes.*.labels", merge_to_sequence),
    ("services.*.annotations", merge_to_sequence),
    ("services.*.build", merge_build),
    ("services.*.build.args", merge_to_sequence),
    ("services.*.build.additional_contexts", merge_to_sequence),
    ("services.*.build.extra_hosts", merge_extra_hosts),
    ("services.*.build.labels", merge_to_sequence),
    ("services.*.command", merge_override),
    ("services.*.depends_on", merge_depends_on),
    ("services.*.deploy.labels", merge_to_sequence),
    ("services.*.dns", merge_to_sequence),
    ("services.*.dns_opt", merge_to_sequence),
    ("services.*.dns_search", merge_to_sequence),
    ("services.*.entrypoint", merge_override),
    ("services.*.env_file", merge_to_sequence),
    ("services.*.label_file", merge_to_sequence),
    ("services.*.environment", merge_to_sequence),
    ("services.*.extra_hosts", merge_extra_hosts),
    ("services.*.healthcheck.test", merge_override),
    ("services.*.labels", merge_to_sequence),
    ("services.*.logging", merge_logging),
    ("services.*.networks", merge_networks),
    ("services.*.sysctls", merge_to_sequence),
    ("services.*.tmpfs", merge_to_sequence),
    ("services.*.ulimits.*", merge_ulimit),
];

fn merge_yaml(e: Value, o: Value, p: &mut Path) -> Result<Value> {
    if let Some((_, m)) = MERGE_SPECIALS.iter().find(|(pat, _)| path_matches(p, pat)) {
        return m(e, o, p);
    }
    if o.is_null() {
        return Ok(e);
    }
    match e {
        Value::Object(m) => match o {
            Value::Object(om) => merge_mappings(m, om, p),
            _ => bail!("cannot override {}", path_string(p)),
        },
        Value::Array(mut a) => match o {
            Value::Array(oa) => {
                a.extend(oa);
                Ok(Value::Array(a))
            }
            _ => bail!("cannot override {}", path_string(p)),
        },
        _ => Ok(o),
    }
}

fn merge_mappings(mut m: Map<String, Value>, other: Map<String, Value>, p: &mut Path) -> Result<Value> {
    for (k, v) in other {
        match m.remove(&k) {
            Some(e) if !k.starts_with("x-") => {
                p.push(k.clone());
                let merged = merge_yaml(e, v, p);
                p.pop();
                m.insert(k, merged?);
            }
            _ => {
                m.insert(k, v);
            }
        }
    }
    Ok(Value::Object(m))
}

fn as_map(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

fn merge_logging(c: Value, o: Value, p: &mut Path) -> Result<Value> {
    let config = as_map(c);
    let other = as_map(o);
    match (other.get("driver"), config.get("driver")) {
        (Some(d), Some(od)) if d != od => Ok(Value::Object(other)),
        _ => merge_mappings(config, other, p),
    }
}

fn to_build(v: Value) -> Map<String, Value> {
    match v {
        Value::String(s) => {
            let mut m = Map::new();
            m.insert("context".into(), Value::String(s));
            m
        }
        other => as_map(other),
    }
}

fn merge_build(c: Value, o: Value, p: &mut Path) -> Result<Value> {
    merge_mappings(to_build(c), to_build(o), p)
}

fn into_mapping(v: Value, default: Option<&Value>) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        Value::Array(a) => a.iter().map(|s| (go_sprint(s), default.cloned().unwrap_or(Value::Null))).collect(),
        _ => Map::new(),
    }
}

fn merge_depends_on(c: Value, o: Value, p: &mut Path) -> Result<Value> {
    let d = json!({"condition": "service_started", "required": true});
    merge_mappings(into_mapping(c, Some(&d)), into_mapping(o, Some(&d)), p)
}

fn merge_networks(c: Value, o: Value, p: &mut Path) -> Result<Value> {
    merge_mappings(into_mapping(c, None), into_mapping(o, None), p)
}

fn into_sequence(v: Value) -> Vec<Value> {
    match v {
        Value::Object(m) => {
            let mut seq: Vec<String> = Vec::new();
            for (k, val) in m {
                match val {
                    Value::Null => seq.push(k),
                    Value::Array(a) => seq.extend(a.iter().map(|x| format!("{}={}", k, go_sprint(x)))),
                    other => seq.push(format!("{}={}", k, go_sprint(&other))),
                }
            }
            seq.sort();
            seq.into_iter().map(Value::String).collect()
        }
        Value::Array(a) => a,
        Value::String(s) => vec![Value::String(s)],
        _ => Vec::new(),
    }
}

fn merge_extra_hosts(c: Value, o: Value, _: &mut Path) -> Result<Value> {
    let mut right = into_sequence(c);
    let left: Vec<Value> = into_sequence(o).into_iter().filter(|v| !right.contains(v)).collect();
    right.extend(left);
    Ok(Value::Array(right))
}

fn merge_to_sequence(c: Value, o: Value, _: &mut Path) -> Result<Value> {
    let mut right = into_sequence(c);
    right.extend(into_sequence(o));
    Ok(Value::Array(right))
}

fn merge_ulimit(_: Value, o: Value, _: &mut Path) -> Result<Value> {
    Ok(o)
}

fn merge_override(_: Value, o: Value, _: &mut Path) -> Result<Value> {
    Ok(o)
}

fn merge_ipam_config(c: Value, o: Value, p: &mut Path) -> Result<Value> {
    let mut maps: Vec<Map<String, Value>> = Vec::new();
    let mut configs: Vec<usize> = Vec::new();
    let mut overrides: Vec<usize> = Vec::new();
    for ov in o.as_array().cloned().unwrap_or_default() {
        overrides.push(maps.len());
        maps.push(into_mapping(ov, None));
    }
    for original in c.as_array().cloned().unwrap_or_default() {
        let right = maps.len();
        maps.push(into_mapping(original, None));
        for &left in &overrides {
            let subnet = maps[left].get("subnet").cloned();
            if subnet != maps[right].get("subnet").cloned() && !configs.iter().any(|&i| maps[i].get("subnet").cloned() == subnet) {
                configs.push(left);
                continue;
            }
            let base = std::mem::take(&mut maps[right]);
            maps[right] = as_map(merge_mappings(base, maps[left].clone(), p)?);
            let merged_subnet = maps[right].get("subnet").cloned();
            match configs.iter().position(|&i| maps[i].get("subnet").cloned() == merged_subnet) {
                Some(i) => configs[i] = right,
                None => configs.push(right),
            }
        }
    }
    Ok(Value::Array(configs.into_iter().map(|i| Value::Object(maps[i].clone())).collect()))
}

type Indexer = fn(&Value, &Path) -> Result<String>;

const UNIQUE: &[(&str, Indexer)] = &[
    ("networks.*.labels", key_value_index),
    ("networks.*.ipam.options", key_value_index),
    ("services.*.annotations", key_value_index),
    ("services.*.build.args", key_value_index),
    ("services.*.build.additional_contexts", key_value_index),
    ("services.*.build.platform", key_value_index),
    ("services.*.build.tags", key_value_index),
    ("services.*.build.labels", key_value_index),
    ("services.*.cap_add", key_value_index),
    ("services.*.cap_drop", key_value_index),
    ("services.*.configs", config_mount_index),
    ("services.*.deploy.labels", key_value_index),
    ("services.*.dns", key_value_index),
    ("services.*.dns_opt", key_value_index),
    ("services.*.dns_search", key_value_index),
    ("services.*.environment", key_value_index),
    ("services.*.env_file", env_file_index),
    ("services.*.expose", expose_index),
    ("services.*.labels", key_value_index),
    ("services.*.links", key_value_index),
    ("services.*.networks.*.aliases", key_value_index),
    ("services.*.networks.*.link_local_ips", key_value_index),
    ("services.*.ports", port_index),
    ("services.*.profiles", key_value_index),
    ("services.*.secrets", secret_mount_index),
    ("services.*.sysctls", key_value_index),
    ("services.*.tmpfs", key_value_index),
    ("services.*.volumes", volume_index),
    ("services.*.devices", device_index),
];

fn enforce_unicity(v: &mut Value, p: &mut Path) -> Result<()> {
    match v {
        Value::Object(m) => {
            for (k, e) in m.iter_mut() {
                p.push(k.clone());
                let r = enforce_unicity(e, p);
                p.pop();
                r?;
            }
        }
        Value::Array(a) => {
            if let Some((_, index)) = UNIQUE.iter().find(|(pat, _)| path_matches(p, pat)) {
                let mut seq: Vec<Value> = Vec::new();
                let mut keys: BTreeMap<String, usize> = BTreeMap::new();
                for (i, entry) in std::mem::take(a).into_iter().enumerate() {
                    let mut ip = p.clone();
                    ip.push(format!("[{}]", i));
                    let key = index(&entry, &ip)?;
                    match keys.get(&key) {
                        Some(j) => seq[*j] = entry,
                        None => {
                            keys.insert(key, seq.len());
                            seq.push(entry);
                        }
                    }
                }
                *a = seq;
            }
        }
        _ => {}
    }
    Ok(())
}

fn key_value_index(v: &Value, p: &Path) -> Result<String> {
    match v {
        Value::String(s) => Ok(s.split_once('=').map(|(k, _)| k.to_string()).unwrap_or_else(|| s.clone())),
        other => bail!("{}: unexpected type {}", path_string(p), go_type_name(other)),
    }
}

fn volume_index(v: &Value, p: &Path) -> Result<String> {
    match v {
        Value::Object(m) => m.get("target").and_then(Value::as_str).map(String::from).ok_or_else(|| anyhow!("service volume {} is missing a mount target", path_string(p))),
        Value::String(s) => Ok(go_sprint(parse_volume(s)?.get("target").unwrap_or(&Value::Null))),
        _ => Ok(String::new()),
    }
}

fn device_index(v: &Value, p: &Path) -> Result<String> {
    match v {
        Value::Object(m) => m.get("target").and_then(Value::as_str).map(String::from).ok_or_else(|| anyhow!("service device {} is missing a mount target", path_string(p))),
        Value::String(s) => {
            let parts: Vec<&str> = s.split(':').collect();
            Ok(parts.get(1).unwrap_or(&parts[0]).to_string())
        }
        _ => Ok(String::new()),
    }
}

fn expose_index(v: &Value, p: &Path) -> Result<String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) if n.is_i64() => Ok(n.to_string()),
        other => bail!("{}: unsupported expose value {}", path_string(p), go_sprint(other)),
    }
}

fn mount_index(v: &Value, p: &Path, default: &str) -> Result<String> {
    match v {
        Value::String(s) => Ok(format!("{}/{}", default, s)),
        Value::Object(m) => Ok(match m.get("target") {
            Some(t) => go_sprint(t),
            None => format!("{}/{}", default, m.get("source").map(go_sprint).unwrap_or_else(|| "%!s(<nil>)".into())),
        }),
        other => bail!("{}: unsupported expose value {}", path_string(p), go_sprint(other)),
    }
}

fn config_mount_index(v: &Value, p: &Path) -> Result<String> {
    mount_index(v, p, "")
}

fn secret_mount_index(v: &Value, p: &Path) -> Result<String> {
    mount_index(v, p, "/run/secrets")
}

fn go_fmt_s(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "%!s(<nil>)".into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => format!("%!s({}={})", go_type_name(other), go_sprint(other)),
    }
}

fn port_index(v: &Value, p: &Path) -> Result<String> {
    match v {
        Value::Number(n) if n.is_i64() => Ok(n.to_string()),
        Value::Object(m) => {
            let target = m.get("target").ok_or_else(|| anyhow!("service ports {} is missing a target port", path_string(p)))?;
            let target = match target {
                Value::Number(n) if n.is_i64() => n.to_string(),
                other => format!("%!d({}={})", go_type_name(other), go_sprint(other)),
            };
            let host = m.get("host_ip").map(|h| go_fmt_s(Some(h))).unwrap_or_else(|| "0.0.0.0".into());
            let proto = m.get("protocol").map(|h| go_fmt_s(Some(h))).unwrap_or_else(|| "tcp".into());
            Ok(format!("{}:{}:{}/{}", host, go_fmt_s(m.get("published")), target, proto))
        }
        Value::String(s) => Ok(s.clone()),
        _ => Ok(String::new()),
    }
}

fn env_file_index(v: &Value, p: &Path) -> Result<String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Object(m) => m.get("path").map(go_sprint).ok_or_else(|| anyhow!("environment path attribute {} is missing", path_string(p))),
        _ => Ok(String::new()),
    }
}

fn omit_empty(v: &mut Value, p: &mut Path) {
    let must = path_matches(p, "services.*.dns");
    let empty = |e: &Value| e.is_null() || e.as_str() == Some("");
    match v {
        Value::Object(m) => {
            let keys: Vec<String> = m.keys().cloned().collect();
            for k in keys {
                if must && empty(&m[&k]) {
                    m.remove(&k);
                    continue;
                }
                p.push(k.clone());
                omit_empty(m.get_mut(&k).unwrap_or(&mut Value::Null), p);
                p.pop();
            }
        }
        Value::Array(a) => {
            if must {
                a.retain(|e| !empty(e));
            }
            p.push("[]".into());
            for e in a.iter_mut() {
                omit_empty(e, p);
            }
            p.pop();
        }
        _ => {}
    }
}

fn transform(v: Value, p: &mut Path) -> Result<Value> {
    let ps = |p: &Path| path_string(p);
    let matched: Option<&str> = [
        "services.*",
        "services.*.build.secrets.*",
        "services.*.build.additional_contexts",
        "services.*.depends_on",
        "services.*.env_file",
        "services.*.label_file",
        "services.*.extends",
        "services.*.networks",
        "services.*.volumes.*",
        "services.*.dns",
        "services.*.devices.*",
        "services.*.secrets.*",
        "services.*.configs.*",
        "services.*.ports",
        "services.*.build",
        "services.*.build.ssh",
        "services.*.ulimits.*",
        "services.*.build.ulimits.*",
        "volumes.*",
        "networks.*",
        "secrets.*",
        "configs.*",
        "include.*",
    ]
    .into_iter()
    .find(|pat| path_matches(p, pat));
    let Some(pat) = matched else {
        return transform_children(v, p);
    };
    Ok(match pat {
        "services.*" | "services.*.extends" | "services.*.build" => match v {
            Value::Object(_) => transform_children(v, p)?,
            Value::String(s) if pat == "services.*.extends" => json!({"service": s}),
            Value::String(s) if pat == "services.*.build" => json!({"context": s}),
            other if pat == "services.*" => other,
            other => bail!("{}: invalid type {} for {}", ps(p), go_type_name(&other), if pat.ends_with("build") { "build" } else { "extends" }),
        },
        "services.*.label_file" | "services.*.dns" => match v {
            Value::String(s) => json!([s]),
            other => other,
        },
        "services.*.build.secrets.*" | "services.*.secrets.*" | "services.*.configs.*" => match v {
            Value::Object(_) => v,
            Value::String(s) => json!({"source": s}),
            other => bail!("{}: unsupported type {}", ps(p), go_type_name(&other)),
        },
        "services.*.build.additional_contexts" => match v {
            Value::Object(_) => v,
            Value::Array(a) => {
                let mut m = Map::new();
                for e in a {
                    let s = go_sprint(&e);
                    let (k, val) = s.split_once('=').ok_or_else(|| anyhow!("{}: invalid value {}, expected key=value", ps(p), s))?;
                    m.insert(k.to_string(), json!(val));
                }
                Value::Object(m)
            }
            other => bail!("{}: invalid type {}", ps(p), go_type_name(&other)),
        },
        "services.*.depends_on" => match v {
            Value::Object(mut m) => {
                for (k, e) in m.iter_mut() {
                    let Value::Object(d) = e else { bail!("{}.{}: unsupported value {}", ps(p), k, go_sprint(e)) };
                    d.entry("condition").or_insert(json!("service_started"));
                    d.entry("required").or_insert(json!(true));
                }
                Value::Object(m)
            }
            Value::Array(a) => Value::Object(a.iter().map(|k| (go_sprint(k), json!({"condition": "service_started", "required": true}))).collect()),
            other => bail!("{}: invalid type {} for depend_on", ps(p), go_type_name(&other)),
        },
        "services.*.env_file" => {
            let item = |e: Value| match e {
                Value::String(s) => json!({"path": s, "required": true}),
                Value::Object(mut m) => {
                    m.entry("required").or_insert(json!(true));
                    Value::Object(m)
                }
                _ => Value::Null,
            };
            match v {
                Value::String(s) => json!([item(Value::String(s))]),
                Value::Array(a) => Value::Array(a.into_iter().map(item).collect()),
                other => bail!("{}: invalid type {} for env_file", ps(p), go_type_name(&other)),
            }
        }
        "services.*.networks" => match v {
            Value::Array(a) => Value::Object(a.iter().map(|n| (go_sprint(n), Value::Null)).collect()),
            other => other,
        },
        "services.*.volumes.*" => match v {
            Value::Object(_) => v,
            Value::String(s) => {
                let mut vol = parse_volume(&s)?;
                if let Some(Value::String(t)) = vol.get("target") {
                    let t = go_clean(t);
                    vol.insert("target".into(), json!(t));
                }
                Value::Object(vol)
            }
            other => bail!("{}: invalid type {} for service volume mount", ps(p), go_type_name(&other)),
        },
        "services.*.devices.*" => match v {
            Value::Object(_) => v,
            Value::String(s) => {
                let arr: Vec<&str> = s.split(':').collect();
                let (src, mut dst, perms) = match arr.len() {
                    1 => (arr[0], "", "rwm"),
                    2 => (arr[0], arr[1], "rwm"),
                    3 => (arr[0], arr[1], arr[2]),
                    _ => bail!("confusing device mapping, please use long syntax: {}", s),
                };
                if dst.is_empty() {
                    dst = src;
                }
                json!({"source": src, "target": dst, "permissions": perms})
            }
            other => bail!("{}: invalid type {} for service volume mount", ps(p), go_type_name(&other)),
        },
        "services.*.ports" => match v {
            Value::Array(a) => {
                let mut ports = Vec::new();
                for e in a {
                    match e {
                        Value::Number(n) if n.is_i64() => ports.extend(parse_port_config(&n.to_string())?),
                        Value::String(s) => ports.extend(parse_port_config(&s)?),
                        Value::Object(_) => ports.push(e),
                        other => bail!("{}: invalid type {} for port", ps(p), go_type_name(&other)),
                    }
                }
                Value::Array(ports)
            }
            other => bail!("{}: invalid type {} for port", ps(p), go_type_name(&other)),
        },
        "services.*.build.ssh" => match v {
            Value::Object(_) => v,
            Value::Array(a) => {
                let mut m = Map::new();
                for e in a {
                    let Value::String(s) = e else { bail!("invalid ssh key type {}", go_type_name(&e)) };
                    match s.split_once('=') {
                        Some((id, path)) => m.insert(id.to_string(), json!(path)),
                        None if s == "default" => m.insert(s, Value::Null),
                        None => bail!("invalid ssh key {:?}", s),
                    };
                }
                Value::Object(m)
            }
            other => bail!("{}: invalid type {} for ssh", ps(p), go_type_name(&other)),
        },
        "services.*.ulimits.*" | "services.*.build.ulimits.*" => match v {
            Value::Object(_) => v,
            Value::Number(ref n) if n.is_i64() => v,
            other => bail!("{}: invalid type {} for external", ps(p), go_type_name(&other)),
        },
        "include.*" => match v {
            Value::String(s) => json!({"path": s}),
            other => other,
        },
        _ => match v {
            Value::Null => Value::Null,
            Value::Object(_) => {
                let mut r = transform_children(v, p)?;
                if let Some(ext) = r.get("external").cloned() {
                    if let Value::Object(em) = ext {
                        r["external"] = json!(true);
                        if let Some(extname) = em.get("name") {
                            match r.get("name") {
                                Some(n) if n != extname => bail!("{}: name and external.name conflict; only use name", ps(p)),
                                Some(_) => {}
                                None => r["name"] = extname.clone(),
                            }
                        }
                    }
                }
                r
            }
            other => bail!("{}: invalid type {}", ps(p), go_type_name(&other)),
        },
    })
}

fn transform_children(v: Value, p: &mut Path) -> Result<Value> {
    Ok(match v {
        Value::Object(m) => {
            let mut out = Map::new();
            for (k, e) in m {
                p.push(k.clone());
                let r = transform(e, p);
                p.pop();
                out.insert(k, r?);
            }
            Value::Object(out)
        }
        Value::Array(a) => {
            p.push("[]".into());
            let r = a.into_iter().map(|e| transform(e, p)).collect::<Result<Vec<_>>>();
            p.pop();
            Value::Array(r?)
        }
        other => other,
    })
}

fn is_file_path(source: &str) -> bool {
    let Some(first) = source.chars().next() else { return false };
    if matches!(first, '.' | '/' | '~') || source.starts_with("\\\\") {
        return true;
    }
    let next = source[first.len_utf8()..].as_bytes().first();
    first.is_alphabetic() && next == Some(&b':')
}

/// compose-go `format.ParseVolume`, encoded as a map.
pub fn parse_volume(spec: &str) -> Result<Map<String, Value>> {
    let mut m = Map::new();
    match spec.len() {
        0 => bail!("invalid empty volume spec"),
        1 | 2 => {
            m.insert("type".into(), json!("volume"));
            m.insert("target".into(), json!(spec));
            return Ok(m);
        }
        _ => {}
    }
    let (mut source, mut target) = (String::new(), String::new());
    let mut read_only = false;
    let mut bind: Option<Map<String, Value>> = None;
    let mut nocopy: Option<bool> = None;
    let mut buffer: Vec<char> = Vec::new();
    let mut err: Option<&str> = None;
    for c in spec.chars().map(Some).chain(std::iter::once(None)) {
        if c == Some(':') && buffer.len() == 1 && buffer[0].is_alphabetic() {
            buffer.push(':');
            continue;
        }
        match c {
            Some(':') | None => {
                let s: String = buffer.iter().collect();
                if buffer.is_empty() {
                    err = Some("empty section between colons");
                } else if source.is_empty() && c.is_none() {
                    target = s;
                } else if source.is_empty() {
                    source = s;
                } else if target.is_empty() {
                    target = s;
                } else if c == Some(':') {
                    err = Some("too many colons");
                } else {
                    for opt in s.split(',') {
                        match opt {
                            "ro" => read_only = true,
                            "rw" => read_only = false,
                            "nocopy" => nocopy = Some(true),
                            "rprivate" | "private" | "rshared" | "shared" | "rslave" | "slave" => {
                                bind.get_or_insert_with(Map::new).insert("propagation".into(), json!(opt));
                            }
                            "z" | "Z" => {
                                bind.get_or_insert_with(Map::new).insert("selinux".into(), json!(opt));
                            }
                            _ => {}
                        }
                    }
                }
                if err.is_some() {
                    break;
                }
                buffer.clear();
            }
            Some(ch) => buffer.push(ch),
        }
    }
    if let Some(e) = err {
        bail!("invalid spec: {}: {}", spec, e);
    }
    let kind = if is_file_path(&source) {
        bind.get_or_insert_with(Map::new).insert("create_host_path".into(), json!(true));
        "bind"
    } else {
        "volume"
    };
    m.insert("type".into(), json!(kind));
    if !source.is_empty() {
        m.insert("source".into(), json!(source));
    }
    if !target.is_empty() {
        m.insert("target".into(), json!(target));
    }
    if read_only {
        m.insert("read_only".into(), json!(true));
    }
    if let Some(b) = bind {
        m.insert("bind".into(), Value::Object(b));
    }
    if kind == "volume" || nocopy.is_some() {
        let mut vol = Map::new();
        if nocopy == Some(true) {
            vol.insert("nocopy".into(), json!(true));
        }
        m.insert("volume".into(), Value::Object(vol));
    }
    Ok(m)
}

fn parse_port_range(s: &str) -> Option<(u64, u64)> {
    match s.split_once('-') {
        Some((a, b)) => {
            let (a, b): (u64, u64) = (a.parse().ok()?, b.parse().ok()?);
            (a <= b && b <= 65535).then_some((a, b))
        }
        None => {
            let a: u64 = s.parse().ok()?;
            (a <= 65535).then_some((a, a))
        }
    }
}

/// compose-go `types.ParsePortConfig` (docker/go-connections nat).
pub fn parse_port_config(raw: &str) -> Result<Vec<Value>> {
    let parts: Vec<&str> = raw.split(':').collect();
    let n = parts.len();
    let container = parts[n - 1];
    let (mut ip, host) = match n {
        1 => (String::new(), ""),
        2 => (String::new(), parts[0]),
        3 => (parts[0].to_string(), parts[1]),
        _ => (parts[..n - 2].join(":"), parts[n - 2]),
    };
    let pp: Vec<&str> = container.split('/').collect();
    let (proto, container) = if container.is_empty() || pp[0].is_empty() {
        ("", "")
    } else if pp.len() == 1 {
        ("tcp", container)
    } else if pp[1].is_empty() {
        ("tcp", pp[0])
    } else {
        (pp[1], pp[0])
    };
    if ip.starts_with('[') {
        ip = ip.trim_start_matches('[').split(']').next().unwrap_or_default().to_string();
    }
    if !ip.is_empty() && ip.parse::<std::net::IpAddr>().is_err() {
        bail!("invalid IP address: {}", ip);
    }
    if container.is_empty() {
        bail!("no port specified: {}<empty>", raw);
    }
    let (start, end) = parse_port_range(container).ok_or_else(|| anyhow!("invalid containerPort: {}", container))?;
    let (mut hstart, mut hend) = (0, 0);
    if !host.is_empty() {
        (hstart, hend) = parse_port_range(host).ok_or_else(|| anyhow!("invalid hostPort: {}", host))?;
    }
    if !host.is_empty() && (end - start) != (hend - hstart) && end != start {
        bail!("invalid ranges specified for container and host Ports: {} and {}", container, host);
    }
    let proto = proto.to_lowercase();
    if !matches!(proto.as_str(), "tcp" | "udp" | "sctp") {
        bail!("invalid proto: {}", proto);
    }
    let mut keyed: Vec<(String, Value)> = Vec::new();
    for i in 0..=(end - start) {
        let cport = start + i;
        let mut hp = if host.is_empty() { String::new() } else { (hstart + i).to_string() };
        if start == end && hstart != hend {
            hp = format!("{}-{}", hp, hend);
        }
        let mut m = Map::new();
        m.insert("mode".into(), json!("ingress"));
        if !ip.is_empty() {
            m.insert("host_ip".into(), json!(ip));
        }
        m.insert("target".into(), json!(cport));
        if !hp.is_empty() {
            m.insert("published".into(), json!(hp));
        }
        m.insert("protocol".into(), json!(proto));
        keyed.push((format!("{}/{}", cport, proto), Value::Object(m)));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(keyed.into_iter().map(|(_, v)| v).collect())
}

fn set_defaults(v: &mut Value, p: &mut Path) {
    let pats = ["services.*.build", "services.*.secrets.*", "services.*.ports.*", "services.*.deploy.resources.reservations.devices.*", "services.*.gpus.*"];
    if let Some(pat) = pats.iter().find(|pat| path_matches(p, pat)) {
        if let Value::Object(m) = v {
            match *pat {
                "services.*.build" => {
                    m.entry("context").or_insert(json!("."));
                }
                "services.*.secrets.*" => {
                    let source = go_fmt_s(m.get("source"));
                    m.entry("target").or_insert(json!(format!("/run/secrets/{}", source)));
                }
                "services.*.ports.*" => {
                    m.entry("protocol").or_insert(json!("tcp"));
                    m.entry("mode").or_insert(json!("ingress"));
                }
                _ => {
                    if !m.contains_key("count") && !m.contains_key("device_ids") {
                        m.insert("count".into(), json!("all"));
                    }
                }
            }
        }
        return;
    }
    match v {
        Value::Object(m) => {
            for (k, e) in m.iter_mut() {
                p.push(k.clone());
                set_defaults(e, p);
                p.pop();
            }
        }
        Value::Array(a) => {
            p.push("[]".into());
            for e in a.iter_mut() {
                set_defaults(e, p);
            }
            p.pop();
        }
        _ => {}
    }
}

/// Go's `path.Clean`.
pub fn go_clean(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let rooted = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !rooted {
                    out.push("..");
                }
            }
            x => out.push(x),
        }
    }
    let joined = out.join("/");
    match (rooted, joined.is_empty()) {
        (true, _) => format!("/{}", joined),
        (false, true) => ".".into(),
        (false, false) => joined,
    }
}

/// Go's `filepath.Join(a, b)`.
pub fn go_join(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => String::new(),
        (true, false) => go_clean(b),
        (false, true) => go_clean(a),
        (false, false) => go_clean(&format!("{}/{}", a, b)),
    }
}

/// Go's `filepath.Dir`.
pub fn go_dir(p: &str) -> String {
    match p.rfind('/') {
        Some(i) => go_clean(&p[..=i]),
        None => ".".into(),
    }
}

/// Go's `filepath.Rel` for two paths of the same kind.
fn go_rel(base: &str, target: &str) -> Option<String> {
    let b = go_clean(base);
    let t = go_clean(target);
    if b == t {
        return Some(".".into());
    }
    if b.starts_with('/') != t.starts_with('/') {
        return None;
    }
    let bp: Vec<&str> = if b == "." { Vec::new() } else { b.split('/').filter(|s| !s.is_empty()).collect() };
    let tp: Vec<&str> = if t == "." { Vec::new() } else { t.split('/').filter(|s| !s.is_empty()).collect() };
    let common = bp.iter().zip(&tp).take_while(|(x, y)| x == y).count();
    if bp[common..].contains(&"..") {
        return None;
    }
    let mut parts: Vec<&str> = vec![".."; bp.len() - common];
    parts.extend(&tp[common..]);
    Some(parts.join("/"))
}

fn loader_abs(dir: &str, p: &str) -> String {
    if p.starts_with('/') {
        p.to_string()
    } else {
        go_join(dir, p)
    }
}

/// `localResourceLoader.Dir`: the directory of `p` relative to `dir`.
fn loader_dir_of(dir: &str, p: &str) -> String {
    let mut path = loader_abs(dir, p);
    if !std::fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
        path = loader_abs(dir, &go_dir(p));
    }
    go_rel(dir, &path).unwrap_or(path)
}

fn expand_user(p: &str) -> String {
    match p.strip_prefix('~') {
        Some(rest) => match std::env::var("HOME") {
            Ok(home) if !home.is_empty() => go_join(&home, rest),
            _ => p.to_string(),
        },
        None => p.to_string(),
    }
}

fn abs_path(dir: &str, v: &str) -> String {
    let v = expand_user(v);
    if v.starts_with('/') || v.is_empty() {
        v
    } else {
        go_join(dir, &v)
    }
}

fn is_windows_abs(p: &str) -> bool {
    let b = p.as_bytes();
    p.starts_with("\\\\") || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
}

fn abs_unix_path(dir: &str, v: &str) -> String {
    let v = expand_user(v);
    if !v.starts_with('/') && !is_windows_abs(&v) {
        go_join(dir, &v)
    } else {
        v
    }
}

fn resolve_symlink(p: &str) -> Result<String> {
    let mut current = String::from(if p.starts_with('/') { "/" } else { "" });
    for part in p.split('/').filter(|s| !s.is_empty()) {
        current = go_join(&current, part);
        if std::fs::symlink_metadata(&current).is_ok_and(|m| m.file_type().is_symlink()) {
            let target = std::fs::canonicalize(&current).map_err(|e| anyhow!("lstat {}: {}", current, io_text(&e)))?;
            return Ok(p.replacen(&current, &target.to_string_lossy(), 1));
        }
    }
    Ok(p.to_string())
}

fn is_remote_context(v: &str) -> bool {
    v.contains("://") || ["https://", "http://", "git://", "ssh://", "github.com/", "git@"].iter().any(|x| v.starts_with(x))
}

/// compose-go `validation.Validate`.
fn validate(v: &Value, p: &mut Path) -> Result<()> {
    let ps = path_string(p);
    if path_matches(p, "volumes.*") {
        return match v {
            Value::Null => Ok(()),
            Value::Object(m) => check_external(m, &ps),
            other => bail!("expected volume, got {}", go_sprint(other)),
        };
    }
    for (pat, keys) in [("configs.*", &["file", "environment", "content"][..]), ("secrets.*", &["file", "environment"][..])] {
        if path_matches(p, pat) {
            let Value::Object(m) = v else { return Ok(()) };
            let count = keys.iter().filter(|k| m.contains_key(**k)).count();
            if count > 1 {
                bail!("{}: {} attributes are mutually exclusive", ps, keys.join("|"));
            }
            if count == 0 && !m.contains_key("driver") && !m.contains_key("external") {
                bail!("{}: one of {} must be set", ps, keys.join("|"));
            }
            return Ok(());
        }
    }
    if path_matches(p, "services.*.develop.watch.*.path") {
        if v.as_str() == Some("") {
            bail!("{}: value can't be blank", ps);
        }
        return Ok(());
    }
    if path_matches(p, "services.*.deploy.resources.reservations.devices.*") || path_matches(p, "services.*.gpus.*") {
        if v.get("count").is_some() && v.get("device_ids").is_some() {
            bail!("{}: \"count\" and \"device_ids\" attributes are exclusive", ps);
        }
        return Ok(());
    }
    match v {
        Value::Object(m) => {
            for (k, e) in m {
                p.push(k.clone());
                let r = validate(e, p);
                p.pop();
                r?;
            }
        }
        Value::Array(a) => {
            p.push("[]".into());
            let r = a.iter().try_for_each(|e| validate(e, p));
            p.pop();
            r?;
        }
        _ => {}
    }
    Ok(())
}

fn check_external(v: &Map<String, Value>, p: &str) -> Result<()> {
    if v.get("external").and_then(Value::as_bool) != Some(true) {
        return Ok(());
    }
    for k in v.keys() {
        if !matches!(k.as_str(), "name" | "external" | "#extensions") && !k.starts_with("x-") {
            bail!("{}: conflicting parameters \"external\" and {:?} specified", p, k);
        }
    }
    Ok(())
}

fn resolve_relative_paths(dict: &mut Value, dir: &str) -> Result<()> {
    resolve_paths_at(dict, &mut Vec::new(), dir)
}

fn resolve_paths_at(v: &mut Value, p: &mut Path, dir: &str) -> Result<()> {
    const PATS: &[&str] = &[
        "services.*.build.context",
        "services.*.build.additional_contexts.*",
        "services.*.build.ssh.*",
        "services.*.env_file.*.path",
        "services.*.label_file.*",
        "services.*.extends.file",
        "services.*.develop.watch.*.path",
        "services.*.volumes.*",
        "configs.*.file",
        "secrets.*.file",
        "volumes.*",
    ];
    if let Some(pat) = PATS.iter().find(|pat| path_matches(p, pat)) {
        match *pat {
            "services.*.build.context" | "services.*.build.additional_contexts.*" => {
                if let Value::String(s) = v {
                    if !is_remote_context(s) {
                        *s = abs_path(dir, s);
                    }
                }
            }
            "services.*.build.ssh.*" | "configs.*.file" | "secrets.*.file" => {
                if let Value::String(s) = v {
                    *s = abs_unix_path(dir, s);
                }
            }
            "services.*.env_file.*.path" | "services.*.label_file.*" | "services.*.extends.file" => match v {
                Value::String(s) => *s = abs_path(dir, s),
                Value::Array(a) => {
                    for e in a.iter_mut() {
                        if let Value::String(s) = e {
                            *s = abs_path(dir, s);
                        }
                    }
                }
                other => bail!("unexpected type {}", go_type_name(other)),
            },
            "services.*.develop.watch.*.path" => {
                if let Value::String(s) = v {
                    *s = resolve_symlink(&abs_path(dir, s))?;
                }
            }
            "services.*.volumes.*" => {
                if let Value::Object(m) = v {
                    if m.get("type").and_then(Value::as_str) == Some("bind") {
                        let src = m.get("source").ok_or_else(|| anyhow!("invalid mount config for type \"bind\": field Source must not be empty"))?;
                        if let Value::String(s) = src {
                            let r = abs_unix_path(dir, s);
                            m.insert("source".into(), json!(r));
                        }
                    }
                }
            }
            _ => {
                if let Value::Object(m) = v {
                    if m.get("driver").and_then(Value::as_str) == Some("local") {
                        if let Some(Value::Object(o)) = m.get_mut("driver_opts") {
                            if o.get("o").and_then(Value::as_str) == Some("bind") {
                                if let Some(Value::String(dev)) = o.get("device").cloned() {
                                    o.insert("device".into(), json!(abs_unix_path(dir, &dev)));
                                }
                            }
                        }
                    }
                }
            }
        }
        return Ok(());
    }
    match v {
        Value::Object(m) => {
            for (k, e) in m.iter_mut() {
                p.push(k.clone());
                let r = resolve_paths_at(e, p, dir);
                p.pop();
                r?;
            }
        }
        Value::Array(a) => {
            p.push("[]".into());
            for e in a.iter_mut() {
                let r = resolve_paths_at(e, p, dir);
                if r.is_err() {
                    p.pop();
                    return r;
                }
            }
            p.pop();
        }
        _ => {}
    }
    Ok(())
}

fn resolve_environment(dict: &mut Value, env: &Env) {
    if let Some(Value::Object(svcs)) = dict.get_mut("services") {
        for s in svcs.values_mut() {
            if let Some(Value::Array(e)) = s.get_mut("environment") {
                let resolved: Vec<Value> = e.iter().filter_map(Value::as_str).map(|k| match env.get(k) {
                    Some(v) => json!(format!("{}={}", k, v)),
                    None => json!(k),
                }).collect();
                *e = resolved;
            }
        }
    }
    for (key, field) in [("secrets", "x-#value"), ("configs", "content")] {
        if let Some(Value::Object(items)) = dict.get_mut(key) {
            for item in items.values_mut() {
                if let Some(name) = item.get("environment").and_then(Value::as_str).map(String::from) {
                    if let Some(found) = env.get(&name) {
                        item[field] = json!(found);
                    }
                }
            }
        }
    }
}

fn resolve_list(a: &Value, env: &Env, keep_empty: bool) -> Value {
    match a {
        Value::Array(items) => Value::Array(items.iter().filter_map(|x| match x {
            Value::String(s) if !s.contains('=') => match env.get(s) {
                Some(v) => Some(json!(format!("{}={}", s, v))),
                None if keep_empty => Some(x.clone()),
                None => None,
            },
            Value::String(_) => Some(x.clone()),
            _ => None,
        }).collect()),
        Value::Object(m) => Value::Object(m.iter().filter_map(|(k, x)| {
            if !x.is_null() {
                return Some((k.clone(), x.clone()));
            }
            match env.get(k) {
                Some(v) => Some((k.clone(), json!(v))),
                None if keep_empty => Some((k.clone(), Value::Null)),
                None => None,
            }
        }).collect()),
        other => other.clone(),
    }
}

fn normalize(dict: &mut Value, env: &Env) {
    let mut networks = dict.get("networks").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut uses_default = false;
    if let Some(Value::Object(svcs)) = dict.get_mut("services") {
        for s in svcs.values_mut() {
            let Value::Object(service) = s else { continue };
            if service.contains_key("network_mode") {
                continue;
            }
            match service.get("networks") {
                Some(Value::Object(n)) if !n.is_empty() => {
                    if n.contains_key("default") {
                        uses_default = true;
                    }
                }
                _ => {
                    service.insert("networks".into(), json!({"default": null}));
                    uses_default = true;
                }
            }
        }
    }
    if uses_default && !networks.contains_key("default") {
        networks.insert("default".into(), Value::Null);
    }
    if !networks.is_empty() {
        dict["networks"] = Value::Object(networks);
    }
    if let Some(Value::Object(svcs)) = dict.get_mut("services") {
        for s in svcs.values_mut() {
            let Value::Object(service) = s else { continue };
            if service.get("pull_policy").and_then(Value::as_str) == Some("if_not_present") {
                service.insert("pull_policy".into(), json!("missing"));
            }
            if let Some(Value::Object(build)) = service.get_mut("build") {
                if build.get("context").is_none_or(Value::is_null) {
                    build.insert("context".into(), json!("."));
                }
                if build.get("dockerfile").is_none_or(Value::is_null) && build.get("dockerfile_inline").is_none_or(Value::is_null) {
                    build.insert("dockerfile".into(), json!("Dockerfile"));
                }
                if let Some(args) = build.get("args").cloned() {
                    build.insert("args".into(), resolve_list(&args, env, false));
                }
            }
            if let Some(e) = service.get("environment").cloned() {
                service.insert("environment".into(), resolve_list(&e, env, true));
            }
            let mut depends_on = service.get("depends_on").and_then(Value::as_object).cloned().unwrap_or_default();
            for l in service.get("links").and_then(Value::as_array).cloned().unwrap_or_default() {
                let link = go_sprint(&l);
                let parts: Vec<&str> = link.split(':').collect();
                let target = if parts.len() == 2 { parts[0].to_string() } else { link.clone() };
                depends_on.entry(target).or_insert(json!({"condition": "service_started", "restart": true, "required": true}));
            }
            for ns in ["network_mode", "ipc", "pid", "uts", "cgroup"] {
                if let Some(shared) = service.get(ns).and_then(Value::as_str).and_then(|r| r.strip_prefix("service:")) {
                    depends_on.entry(shared.to_string()).or_insert(json!({"condition": "service_started", "restart": true, "required": true}));
                }
            }
            if let Some(Value::Array(vols)) = service.get_mut("volumes") {
                for vol in vols.iter_mut() {
                    if let Some(Value::String(t)) = vol.get("target") {
                        let t = go_clean(t);
                        vol["target"] = json!(t);
                    }
                }
            }
            for vf in service.get("volumes_from").and_then(Value::as_array).cloned().unwrap_or_default() {
                let vol = go_sprint(&vf);
                if !vol.starts_with("container:") {
                    let svc = vol.split(':').next().unwrap_or_default().to_string();
                    depends_on.entry(svc).or_insert(json!({"condition": "service_started", "restart": false, "required": true}));
                }
            }
            if !depends_on.is_empty() {
                service.insert("depends_on".into(), Value::Object(depends_on));
            }
        }
    }
    let project = go_sprint(&dict["name"]);
    for key in ["networks", "volumes", "configs", "secrets"] {
        if let Some(Value::Object(top)) = dict.get_mut(key) {
            for (k, r) in top.iter_mut() {
                if r.is_null() {
                    *r = json!({});
                }
                if r.get("name").is_none_or(Value::is_null) {
                    let external = r.get("external").is_some_and(|x| matches!(go_sprint(x).as_str(), "1" | "t" | "T" | "TRUE" | "true" | "True"));
                    r["name"] = json!(if external { k.clone() } else { format!("{}_{}", project, k) });
                }
            }
        }
    }
}

const USER_DEFINED: &[&str] = &["services", "services.*.depends_on", "volumes", "networks", "secrets", "configs"];

fn process_extensions(v: &mut Value, p: &mut Path) {
    let user_defined = USER_DEFINED.iter().any(|u| path_matches(p, u));
    match v {
        Value::Object(m) => {
            let mut extras = Map::new();
            if !user_defined {
                let keys: Vec<String> = m.keys().filter(|k| k.starts_with("x-")).cloned().collect();
                for k in keys {
                    if let Some(x) = m.remove(&k) {
                        extras.insert(k, x);
                    }
                }
            }
            for (k, e) in m.iter_mut() {
                p.push(k.clone());
                process_extensions(e, p);
                p.pop();
            }
            if !extras.is_empty() {
                m.insert("#extensions".into(), Value::Object(extras));
            }
        }
        Value::Array(a) => {
            for (i, e) in a.iter_mut().enumerate() {
                if e.is_object() {
                    p.push(i.to_string());
                    process_extensions(e, p);
                    p.pop();
                }
            }
        }
        _ => {}
    }
}

const INVALID: &str = "invalid compose project";

fn check_consistency(dict: &mut Value, enabled: &BTreeSet<String>) -> Result<()> {
    let all = services(dict);
    let networks = dict["networks"].as_object().cloned().unwrap_or_default();
    let volumes = dict["volumes"].as_object().cloned().unwrap_or_default();
    let secrets = dict["secrets"].as_object().cloned().unwrap_or_default();
    let configs = dict["configs"].as_object().cloned().unwrap_or_default();
    for name in enabled {
        let s = &all[name];
        let build = &s["build"];
        if build.is_null() && s["image"].as_str().is_none_or(str::is_empty) {
            bail!("service {:?} has neither an image nor a build context specified: {}", name, INVALID);
        }
        if !build.is_null() {
            let nonempty = |k: &str| build[k].as_str().is_some_and(|x| !x.is_empty());
            if nonempty("dockerfile_inline") && nonempty("dockerfile") {
                bail!("service {:?} declares mutualy exclusive dockerfile and dockerfile_inline: {}", name, INVALID);
            }
            let platforms: Vec<String> = build["platforms"].as_array().into_iter().flatten().map(go_sprint).collect();
            if let Some(platform) = s["platform"].as_str().filter(|p| !p.is_empty()) {
                if !platforms.is_empty() && !platforms.iter().any(|p| p == platform) {
                    bail!("service.build.platforms MUST include service.platform {:?}: {}", platform, INVALID);
                }
            }
        }
        let service_networks = s["networks"].as_object().cloned().unwrap_or_default();
        if s["network_mode"].as_str().is_some_and(|m| !m.is_empty()) && !service_networks.is_empty() {
            bail!("service {} declares mutually exclusive `network_mode` and `networks`: {}", name, INVALID);
        }
        for n in service_networks.keys() {
            if !networks.contains_key(n) {
                bail!("service {:?} refers to undefined network {}: {}", name, n, INVALID);
            }
        }
        let test = compose_model::healthcheck_test(&s["healthcheck"]["test"]);
        if let Some(first) = test.first() {
            if !matches!(first.as_str(), "CMD" | "CMD-SHELL" | "NONE") {
                bail!("healthcheck.test must start either by \"CMD\", \"CMD-SHELL\" or \"NONE\"");
            }
        }
        for (dep, cfg) in s["depends_on"].as_object().into_iter().flatten() {
            if !enabled.contains(dep) {
                let disabled = all.contains_key(dep);
                if disabled && cfg["required"].as_bool() == Some(false) {
                    continue;
                }
                bail!("service {:?} depends on undefined service {:?}: {}", name, dep, INVALID);
            }
        }
        if let Some(shared) = s["network_mode"].as_str().and_then(|m| m.strip_prefix("service:")) {
            if !enabled.contains(shared) {
                bail!("service {:?} not found for network_mode 'service:{}'", shared, shared);
            }
        }
        for v in s["volumes"].as_array().into_iter().flatten() {
            if v["type"] == "volume" {
                if let Some(src) = v["source"].as_str().filter(|x| !x.is_empty()) {
                    if !volumes.contains_key(src) {
                        bail!("service {:?} refers to undefined volume {}: {}", name, src, INVALID);
                    }
                }
            }
        }
        for sec in build["secrets"].as_array().into_iter().flatten() {
            let src = go_sprint(&sec["source"]);
            if !secrets.contains_key(&src) {
                bail!("service {:?} refers to undefined build secret {}: {}", name, src, INVALID);
            }
        }
        for c in s["configs"].as_array().into_iter().flatten() {
            let src = go_sprint(&c["source"]);
            if !configs.contains_key(&src) {
                bail!("service {:?} refers to undefined config {}: {}", name, src, INVALID);
            }
        }
        for sec in s["secrets"].as_array().into_iter().flatten() {
            let src = go_sprint(&sec["source"]);
            if !secrets.contains_key(&src) {
                bail!("service {:?} refers to undefined secret {}: {}", name, src, INVALID);
            }
        }
        let deploy = &s["deploy"];
        let scale = s["scale"].as_i64();
        if let (Some(sc), true) = (scale, deploy.is_object()) {
            if let Some(r) = deploy["replicas"].as_i64() {
                if r != sc {
                    bail!("services.{}: can't set distinct values on 'scale' and 'deploy.replicas': {}", name, INVALID);
                }
            }
            dict["services"][name]["deploy"]["replicas"] = json!(sc);
        }
        let limits = &deploy["resources"]["limits"];
        let reservations = &deploy["resources"]["reservations"];
        let cpus = compose_model::float32(&s["cpus"]);
        if cpus != 0.0 && deploy.is_object() && limits.is_object() && compose_model::float32(&limits["cpus"]) != cpus {
            bail!("services.{}: can't set distinct values on 'cpus' and 'deploy.resources.limits.cpus': {}", name, INVALID);
        }
        let mem = compose_model::unit_bytes(&s["mem_limit"]);
        if mem != 0 && deploy.is_object() && limits.is_object() && compose_model::unit_bytes(&limits["memory"]) != mem {
            bail!("services.{}: can't set distinct values on 'mem_limit' and 'deploy.resources.limits.memory': {}", name, INVALID);
        }
        let res = compose_model::unit_bytes(&s["mem_reservation"]);
        if res != 0 && deploy.is_object() && reservations.is_object() && compose_model::unit_bytes(&reservations["memory"]) != res {
            bail!("services.{}: can't set distinct values on 'mem_reservation' and 'deploy.resources.reservations.memory': {}", name, INVALID);
        }
        let pids = s["pids_limit"].as_i64().unwrap_or(0);
        if pids != 0 && deploy.is_object() && limits.is_object() && limits["pids"].as_i64().unwrap_or(0) != pids {
            bail!("services.{}: can't set distinct values on 'pids_limit' and 'deploy.resources.limits.pids': {}", name, INVALID);
        }
        let get_scale = scale.or_else(|| deploy["replicas"].as_i64()).unwrap_or(1);
        if get_scale > 1 && s["container_name"].as_str().is_some_and(|c| !c.is_empty()) {
            let attr = if scale.is_some() { "scale" } else { "deploy.replicas" };
            bail!("services.{}: can't set container_name and {} as container name must be unique: {}", attr, name, INVALID);
        }
        for w in s["develop"]["watch"].as_array().into_iter().flatten() {
            let action = w["action"].as_str().unwrap_or_default();
            if w["target"].as_str().is_none_or(str::is_empty) && action != "rebuild" && action != "restart" {
                bail!("services.{}.develop.watch: target is required for non-rebuild actions: {}", name, INVALID);
            }
        }
    }
    for (name, secret) in &secrets {
        if secret["external"].as_bool() == Some(true) {
            continue;
        }
        if secret["file"].as_str().is_none_or(str::is_empty) && secret["environment"].as_str().is_none_or(str::is_empty) {
            bail!("secret {:?} must declare either `file` or `environment`: {}", name, INVALID);
        }
    }
    check_cycle(&all, enabled)
}

fn check_cycle(all: &Map<String, Value>, enabled: &BTreeSet<String>) -> Result<()> {
    fn children(all: &Map<String, Value>, enabled: &BTreeSet<String>, n: &str) -> Vec<String> {
        all[n]["depends_on"].as_object().into_iter().flatten().map(|(k, _)| k.clone()).filter(|k| enabled.contains(k)).collect()
    }
    fn search(all: &Map<String, Value>, enabled: &BTreeSet<String>, path: &mut Vec<String>) -> Result<()> {
        let last = path.last().cloned().unwrap_or_default();
        for c in children(all, enabled, &last) {
            if let Some(i) = path.iter().position(|x| *x == c) {
                bail!("dependency cycle detected: {} -> {}", path[i..].join(" -> "), c);
            }
            path.push(c);
            search(all, enabled, path)?;
            path.pop();
        }
        Ok(())
    }
    for n in enabled {
        search(all, enabled, &mut vec![n.clone()])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_yaml(name: &str, files: &[(&str, &str)], main: &[&str]) -> (String, String) {
        let dir = std::env::temp_dir().join(format!("fdock-compose-load-{}-{}", std::process::id(), name)).join(name);
        for (rel, text) in files {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
        }
        let d = dir.display().to_string();
        let paths: Vec<String> = main.iter().map(|m| format!("{}/{}", d, m)).collect();
        let mut model = load(&paths, &d, &Env::new(), name, &[]).unwrap();
        (d, model.config(&[], &[], Fmt::Yaml).unwrap())
    }

    #[test]
    fn extends_in_one_file_merge_by_compose_spec_merge_rules() {
        let files: &[(&str, &str)] = &[("compose.yaml", "services:\n  base:\n    image: alpine\n    command: echo base\n    environment: {A: \"1\", B: \"2\"}\n    ports: [\"80:80\"]\n    labels: [x=1]\n    depends_on: [other]\n    volumes: [\"./d:/d\"]\n  mid:\n    extends: base\n    environment: [B=3, C=4]\n    ports: [\"81:81\", \"80:80\"]\n    command: [echo, mid]\n  top:\n    extends: {service: mid}\n    labels: {y: \"2\"}\n    healthcheck: {test: [CMD, a], interval: 5s}\n  other: {image: alpine}\n")];
        let (dir, got) = config_yaml("ext_same", files, &["compose.yaml"]);
        assert_eq!(got, "name: ext_same\nservices:\n  base:\n    command:\n      - echo\n      - base\n    depends_on:\n      other:\n        condition: service_started\n        required: true\n    environment:\n      A: \"1\"\n      B: \"2\"\n    image: alpine\n    labels:\n      x: \"1\"\n    networks:\n      default: null\n    ports:\n      - mode: ingress\n        target: 80\n        published: \"80\"\n        protocol: tcp\n    volumes:\n      - type: bind\n        source: /w/ext_same/d\n        target: /d\n        bind:\n          create_host_path: true\n  mid:\n    command:\n      - echo\n      - mid\n    environment:\n      A: \"1\"\n      B: \"3\"\n      C: \"4\"\n    image: alpine\n    labels:\n      x: \"1\"\n    networks:\n      default: null\n    ports:\n      - mode: ingress\n        target: 80\n        published: \"80\"\n        protocol: tcp\n      - mode: ingress\n        target: 81\n        published: \"81\"\n        protocol: tcp\n    volumes:\n      - type: bind\n        source: /w/ext_same/d\n        target: /d\n        bind:\n          create_host_path: true\n  other:\n    image: alpine\n    networks:\n      default: null\n  top:\n    command:\n      - echo\n      - mid\n    environment:\n      A: \"1\"\n      B: \"3\"\n      C: \"4\"\n    healthcheck:\n      test:\n        - CMD\n        - a\n      interval: 5s\n    image: alpine\n    labels:\n      x: \"1\"\n      \"y\": \"2\"\n    networks:\n      default: null\n    ports:\n      - mode: ingress\n        target: 80\n        published: \"80\"\n        protocol: tcp\n      - mode: ingress\n        target: 81\n        published: \"81\"\n        protocol: tcp\n    volumes:\n      - type: bind\n        source: /w/ext_same/d\n        target: /d\n        bind:\n          create_host_path: true\nnetworks:\n  default:\n    name: ext_same_default\n".replace("/w/ext_same", &dir));
    }

    #[test]
    fn reset_and_override_tags_drop_and_replace_extended_values() {
        let files: &[(&str, &str)] = &[("compose.yaml", "services:\n  base: {image: x, ports: [\"80:80\"], environment: {A: \"1\"}, command: [a]}\n  web:\n    extends: base\n    ports: !reset []\n    command: !reset null\n    environment: !override {B: \"2\"}\n")];
        let (dir, got) = config_yaml("ext_reset", files, &["compose.yaml"]);
        assert_eq!(got, "name: ext_reset\nservices:\n  base:\n    command:\n      - a\n    environment:\n      A: \"1\"\n    image: x\n    networks:\n      default: null\n    ports:\n      - mode: ingress\n        target: 80\n        published: \"80\"\n        protocol: tcp\n  web:\n    environment:\n      B: \"2\"\n    image: x\n    networks:\n      default: null\nnetworks:\n  default:\n    name: ext_reset_default\n".replace("/w/ext_reset", &dir));
    }

    #[test]
    fn override_file_merges_by_compose_go_merge_rules() {
        let files: &[(&str, &str)] = &[("compose.override.yaml", "services:\n  a:\n    command: [echo, two]\n    ports: [\"80:80\", \"81:81\"]\n    environment: [B=2, A=3]\n    labels: {l2: b}\n    volumes: [\"./b:/a\", \"./c:/c\"]\n    dns: [1.1.1.1]\n    networks: {n2: {aliases: [x]}}\n    logging: {options: {c: d}}\n    ulimits: {nofile: 5}\n    healthcheck: {test: [CMD, b]}\n    depends_on: {c: {condition: service_healthy}}\n    extra_hosts: {h2: 2.2.2.2}\n    deploy: {resources: {limits: {cpus: \"0.5\"}}}\n  c: {image: z}\n"), ("compose.yaml", "services:\n  a:\n    image: x\n    command: echo one\n    ports: [\"80:80\"]\n    environment: {A: \"1\"}\n    labels: [l1=a]\n    volumes: [\"./a:/a\", \"v:/v\"]\n    dns: 8.8.8.8\n    networks: [n1]\n    logging: {driver: json-file, options: {a: b}}\n    ulimits: {nofile: {soft: 1, hard: 2}}\n    healthcheck: {test: [CMD, a], interval: 5s}\n    depends_on: [b]\n    extra_hosts: [\"h:1.1.1.1\"]\n    deploy: {resources: {limits: {memory: 10M}}}\n  b: {image: y}\nnetworks: {n1: {}, n2: {}}\nvolumes: {v: {}}\n")];
        let (dir, got) = config_yaml("merge_extra", files, &["compose.yaml", "compose.override.yaml"]);
        assert_eq!(got, "name: merge_extra\nservices:\n  a:\n    command:\n      - echo\n      - two\n    depends_on:\n      b:\n        condition: service_started\n        required: true\n      c:\n        condition: service_healthy\n        required: true\n    deploy:\n      resources:\n        limits:\n          cpus: 0.5\n          memory: \"10485760\"\n    dns:\n      - 8.8.8.8\n      - 1.1.1.1\n    environment:\n      A: \"3\"\n      B: \"2\"\n    extra_hosts:\n      - h2=2.2.2.2\n      - h=1.1.1.1\n    healthcheck:\n      test:\n        - CMD\n        - b\n      interval: 5s\n    image: x\n    labels:\n      l1: a\n      l2: b\n    logging:\n      driver: json-file\n      options:\n        a: b\n        c: d\n    networks:\n      n1: null\n      n2:\n        aliases:\n          - x\n    ports:\n      - mode: ingress\n        target: 80\n        published: \"80\"\n        protocol: tcp\n      - mode: ingress\n        target: 81\n        published: \"81\"\n        protocol: tcp\n    ulimits:\n      nofile: 5\n    volumes:\n      - type: bind\n        source: /w/merge_extra/b\n        target: /a\n        bind:\n          create_host_path: true\n      - type: volume\n        target: v:/v\n        volume: {}\n      - type: bind\n        source: /w/merge_extra/c\n        target: /c\n        bind:\n          create_host_path: true\n  b:\n    image: \"y\"\n    networks:\n      default: null\n  c:\n    image: z\n    networks:\n      default: null\nnetworks:\n  default:\n    name: merge_extra_default\n  n1:\n    name: merge_extra_n1\n  n2:\n    name: merge_extra_n2\n".replace("/w/merge_extra", &dir));
    }

    #[test]
    fn include_resolves_paths_and_env_from_the_included_directory() {
        let files: &[(&str, &str)] = &[("compose.yaml", "include:\n  - inc/compose.yaml\nservices:\n  main: {image: alpine, depends_on: [incsvc]}\n"), ("inc/.env", "INC_TAG=3.19\nFROM_INC=yes\n"), ("inc/compose.yaml", "services:\n  incsvc:\n    image: \"alpine:${INC_TAG:-latest}\"\n    volumes: [\"./data:/data\"]\n    env_file: e.env\n    environment: [FROM_INC]\nvolumes:\n  incvol: {}\n"), ("inc/e.env", "E=1\n")];
        let (dir, got) = config_yaml("include_short", files, &["compose.yaml"]);
        assert_eq!(got, "name: include_short\nservices:\n  incsvc:\n    environment:\n      E: \"1\"\n      FROM_INC: \"yes\"\n    image: alpine:3.19\n    networks:\n      default: null\n    volumes:\n      - type: bind\n        source: /w/include_short/inc/data\n        target: /data\n        bind:\n          create_host_path: true\n  main:\n    depends_on:\n      incsvc:\n        condition: service_started\n        required: true\n    image: alpine\n    networks:\n      default: null\nnetworks:\n  default:\n    name: include_short_default\n".replace("/w/include_short", &dir));
    }


    #[test]
    fn go_paths() {
        assert_eq!(go_clean("a/../b/./c/"), "b/c");
        assert_eq!(go_clean("/../x"), "/x");
        assert_eq!(go_join("sub", "../common/c.yml"), "common/c.yml");
        assert_eq!(go_rel("/w", "/w/sub").as_deref(), Some("sub"));
        assert_eq!(go_rel("/w/a", "/w/b/c").as_deref(), Some("../b/c"));
        assert_eq!(go_dir("sub/base.yml"), "sub");
        assert_eq!(go_dir("base.yml"), ".");
    }

    #[test]
    fn short_volumes_parse_like_compose_go() {
        assert_eq!(Value::Object(parse_volume("./b:/b:ro").unwrap()), json!({"type": "bind", "source": "./b", "target": "/b", "read_only": true, "bind": {"create_host_path": true}}));
        assert_eq!(Value::Object(parse_volume("vol:/v:nocopy").unwrap()), json!({"type": "volume", "source": "vol", "target": "/v", "volume": {"nocopy": true}}));
        assert_eq!(Value::Object(parse_volume("/anon").unwrap()), json!({"type": "volume", "target": "/anon", "volume": {}}));
        assert_eq!(Value::Object(parse_volume("v:/v").unwrap()), json!({"type": "volume", "target": "v:/v", "volume": {}}));
        assert_eq!(Value::Object(parse_volume("./x:/x:rw,z").unwrap()), json!({"type": "bind", "source": "./x", "target": "/x", "bind": {"selinux": "z", "create_host_path": true}}));
        assert_eq!(parse_volume("ab:cd:ef:gh").unwrap_err().to_string(), "invalid spec: ab:cd:ef:gh: too many colons");
    }

    #[test]
    fn short_ports_parse_like_compose_go() {
        assert_eq!(parse_port_config("3000-3001:4000-4001").unwrap(), vec![json!({"mode": "ingress", "target": 4000, "published": "3000", "protocol": "tcp"}), json!({"mode": "ingress", "target": 4001, "published": "3001", "protocol": "tcp"})]);
        assert_eq!(parse_port_config("[::1]:81:81").unwrap(), vec![json!({"mode": "ingress", "host_ip": "::1", "target": 81, "published": "81", "protocol": "tcp"})]);
        assert_eq!(parse_port_config("127.0.0.1:53:53/udp").unwrap()[0]["protocol"], "udp");
        assert_eq!(parse_port_config("3000-3005:80").unwrap(), vec![json!({"mode": "ingress", "target": 80, "published": "3000-3005", "protocol": "tcp"})]);
        assert_eq!(parse_port_config("9000").unwrap(), vec![json!({"mode": "ingress", "target": 9000, "protocol": "tcp"})]);
    }
}
