use crate::health::parse_duration;
use crate::vmguest::client_var;
use crate::{engine_swarm as swarm, format, network, util};
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use clap::Subcommand;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

const NS_LABEL: &str = "com.docker.stack.namespace";

#[derive(Subcommand)]
#[command(defer = true)]
pub enum StackCmd {
    #[command(visible_alias = "up")]
    Deploy {
        #[arg(short = 'c', long = "compose-file")]
        compose_file: Vec<String>,
        #[arg(long)]
        prune: bool,
        #[arg(long = "resolve-image")]
        resolve_image: Option<String>,
        #[arg(long = "with-registry-auth")]
        with_registry_auth: bool,
        #[arg(short = 'd', long, default_value_t = true, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
        detach: bool,
        #[arg(short = 'q', long)]
        quiet: bool,
        stack: String,
    },
    #[command(visible_alias = "list")]
    Ls {
        #[arg(long)]
        format: Option<String>,
    },
    Ps {
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(long = "no-trunc")]
        no_trunc: bool,
        #[arg(short = 'f', long)]
        filter: Vec<String>,
        #[arg(long)]
        format: Option<String>,
        stack: String,
    },
    Services {
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(short = 'f', long)]
        filter: Vec<String>,
        stack: String,
    },
    #[command(visible_aliases = ["remove", "down"])]
    Rm {
        #[arg(short = 'd', long, default_value_t = true, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
        detach: bool,
        stacks: Vec<String>,
    },
}

fn interpolate(s: &str) -> Result<String> {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('$') => {
                chars.next();
                out.push('$');
            }
            Some('{') => {
                chars.next();
                let mut expr = String::new();
                for c in chars.by_ref() {
                    if c == '}' {
                        break;
                    }
                    expr.push(c);
                }
                let (name, rest) = match expr.find([':', '-', '?']) {
                    Some(i) => (&expr[..i], &expr[i..]),
                    None => (expr.as_str(), ""),
                };
                let val = client_var(name);
                let v = if let Some(d) = rest.strip_prefix(":-") {
                    val.filter(|v| !v.is_empty()).unwrap_or_else(|| d.to_string())
                } else if let Some(d) = rest.strip_prefix('-') {
                    val.unwrap_or_else(|| d.to_string())
                } else if let Some(m) = rest.strip_prefix(":?").or_else(|| rest.strip_prefix('?')) {
                    val.filter(|v| !v.is_empty()).ok_or_else(|| anyhow!("required variable {} is missing a value: {}", name, m))?
                } else {
                    val.unwrap_or_default()
                };
                out.push_str(&v);
            }
            Some(c2) if c2.is_ascii_alphabetic() || *c2 == '_' => {
                let mut name = String::new();
                while let Some(c) = chars.peek() {
                    if c.is_ascii_alphanumeric() || *c == '_' {
                        name.push(*c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                out.push_str(&client_var(&name).unwrap_or_default());
            }
            _ => out.push('$'),
        }
    }
    Ok(out)
}

fn interpolate_value(v: &mut Value) -> Result<()> {
    match v {
        Value::String(s) => *s = interpolate(s)?,
        Value::Array(a) => {
            for x in a {
                interpolate_value(x)?;
            }
        }
        Value::Object(m) => {
            for x in m.values_mut() {
                interpolate_value(x)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(b), Value::Object(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(existing) if existing.is_object() && v.is_object() => merge(existing, v),
                    _ => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (b, o) => *b = o,
    }
}

pub fn load(files: &[String]) -> Result<(Value, PathBuf)> {
    let files: Vec<String> = if files.is_empty() { vec!["docker-compose.yml".into()] } else { files.to_vec() };
    let mut doc = json!({});
    for f in &files {
        let text = if f == "-" {
            let mut s = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
            s
        } else {
            std::fs::read_to_string(f).with_context(|| format!("open {}", f))?
        };
        let v: Value = serde_yaml::from_str(&text).with_context(|| format!("parse {}", f))?;
        merge(&mut doc, v);
    }
    interpolate_value(&mut doc)?;
    let dir = Path::new(&files[0]).parent().map(|p| if p.as_os_str().is_empty() { Path::new(".") } else { p }).unwrap_or(Path::new(".")).to_path_buf();
    Ok((doc, dir))
}

fn str_or_list(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => crate::build::split_words(s),
        Value::Array(a) => a.iter().map(scalar).collect(),
        _ => vec![],
    }
}

fn scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn kv(v: &Value, sep: char) -> BTreeMap<String, String> {
    match v {
        Value::Object(m) => m.iter().map(|(k, v)| (k.clone(), scalar(v))).collect(),
        Value::Array(a) => a.iter().map(scalar).map(|s| s.split_once(sep).map(|(k, v)| (k.to_string(), v.to_string())).unwrap_or((s, String::new()))).collect(),
        _ => BTreeMap::new(),
    }
}

fn dur_ns(v: &Value) -> Result<Option<i64>> {
    match v {
        Value::Null => Ok(None),
        Value::Number(n) => Ok(n.as_i64().map(|s| s * 1_000_000_000)),
        other => Ok(Some(parse_duration(&scalar(other))?)),
    }
}

fn scoped(stack: &str, name: &str) -> String {
    format!("{}_{}", stack, name)
}

fn labels_with_ns(stack: &str, v: &Value) -> BTreeMap<String, String> {
    let mut l = kv(v, '=');
    l.insert(NS_LABEL.into(), stack.into());
    l
}

fn resource_name(stack: &str, key: &str, def: &Value) -> String {
    def["name"].as_str().map(String::from).unwrap_or_else(|| if def["external"].as_bool().unwrap_or(false) { key.to_string() } else { scoped(stack, key) })
}

fn port_spec(v: &Value) -> Result<Vec<Value>> {
    if v.is_object() {
        let target = v["target"].as_u64().ok_or_else(|| anyhow!("port target is required"))?;
        return Ok(vec![json!({"Protocol": v["protocol"].as_str().unwrap_or("tcp"), "TargetPort": target, "PublishedPort": v["published"].as_u64().or_else(|| v["published"].as_str().and_then(|s| s.parse().ok())).unwrap_or(0), "PublishMode": v["mode"].as_str().unwrap_or("ingress")})]);
    }
    let s = scalar(v);
    let (ports, proto) = s.split_once('/').unwrap_or((&s, "tcp"));
    let parts: Vec<&str> = ports.split(':').collect();
    let (published, target) = match parts.as_slice() {
        [t] => ("", *t),
        [p, t] => (*p, *t),
        [_, p, t] => (*p, *t),
        _ => bail!("invalid port {:?}", s),
    };
    let range = |r: &str| -> Result<Vec<u64>> {
        if r.is_empty() {
            return Ok(vec![]);
        }
        match r.split_once('-') {
            Some((a, b)) => Ok((a.parse::<u64>()?..=b.parse::<u64>()?).collect()),
            None => Ok(vec![r.parse()?]),
        }
    };
    let targets = range(target)?;
    let pubs = range(published)?;
    Ok(targets.iter().enumerate().map(|(i, t)| json!({"Protocol": proto, "TargetPort": t, "PublishedPort": pubs.get(i).copied().unwrap_or(0), "PublishMode": "ingress"})).collect())
}

fn mount_spec(stack: &str, v: &Value, volumes: &Value, dir: &Path) -> Result<Value> {
    let (kind, source, target, ro) = if v.is_object() {
        (v["type"].as_str().unwrap_or("volume").to_string(), scalar(&v["source"]), scalar(&v["target"]), v["read_only"].as_bool().unwrap_or(false))
    } else {
        let s = scalar(v);
        let parts: Vec<&str> = s.split(':').collect();
        match parts.as_slice() {
            [t] => ("volume".to_string(), String::new(), t.to_string(), false),
            [src, t] => (if src.starts_with('/') || src.starts_with('.') || src.starts_with('~') { "bind" } else { "volume" }.to_string(), src.to_string(), t.to_string(), false),
            [src, t, mode] => (if src.starts_with('/') || src.starts_with('.') || src.starts_with('~') { "bind" } else { "volume" }.to_string(), src.to_string(), t.to_string(), mode.split(',').any(|m| m == "ro")),
            _ => bail!("invalid volume spec {:?}", s),
        }
    };
    let mut m = json!({"Type": kind, "Target": target, "ReadOnly": ro});
    if !source.is_empty() {
        let src = match kind.as_str() {
            "bind" => {
                let home = source.strip_prefix('~').and_then(|rest| Some(client_var("HOME")? + rest));
                let p = dir.join(home.as_deref().unwrap_or(&source));
                std::path::absolute(&p)?.to_string_lossy().to_string()
            }
            "volume" => {
                if volumes.get(&source).is_none() {
                    bail!("undefined volume {:?}", source);
                }
                resource_name(stack, &source, &volumes[&source])
            }
            _ => source.clone(),
        };
        m["Source"] = json!(src);
        if kind == "volume" {
            m["VolumeOptions"] = json!({"Labels": {NS_LABEL: stack}});
        }
    }
    Ok(m)
}

fn file_refs(stack: &str, kind: &str, list: &Value, defs: &Value, ids: &HashMap<String, String>) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for item in list.as_array().cloned().unwrap_or_default() {
        let (source, target, uid, gid, mode) = if item.is_object() {
            (scalar(&item["source"]), item["target"].as_str().map(String::from), scalar(&item["uid"]), scalar(&item["gid"]), item["mode"].as_u64())
        } else {
            (scalar(&item), None, String::new(), String::new(), None)
        };
        let def = defs.get(&source).ok_or_else(|| anyhow!("undefined {} {:?}", &kind[..kind.len() - 1], source))?;
        let name = resource_name(stack, &source, def);
        let id = ids.get(&name).cloned().ok_or_else(|| anyhow!("{} {} not found", &kind[..kind.len() - 1], name))?;
        let target = target.unwrap_or_else(|| if kind == "secrets" { source.clone() } else { format!("/{}", source) });
        let file = json!({"Name": target, "UID": if uid.is_empty() { "0".into() } else { uid }, "GID": if gid.is_empty() { "0".into() } else { gid }, "Mode": mode.unwrap_or(0o444)});
        out.push(if kind == "secrets" { json!({"File": file, "SecretID": id, "SecretName": name}) } else { json!({"File": file, "ConfigID": id, "ConfigName": name}) });
    }
    Ok(out)
}

fn update_cfg(v: &Value) -> Result<Option<Value>> {
    if v.is_null() {
        return Ok(None);
    }
    let mut u = json!({"Parallelism": v["parallelism"].as_u64().unwrap_or(1), "FailureAction": v["failure_action"].as_str().unwrap_or("pause"), "Order": v["order"].as_str().unwrap_or("stop-first"), "MaxFailureRatio": v["max_failure_ratio"].as_f64().unwrap_or(0.0)});
    if let Some(d) = dur_ns(&v["delay"])? {
        u["Delay"] = json!(d);
    }
    u["Monitor"] = json!(dur_ns(&v["monitor"])?.unwrap_or(5_000_000_000));
    Ok(Some(u))
}

fn service_spec(stack: &str, name: &str, s: &Value, doc: &Value, dir: &Path, secret_ids: &HashMap<String, String>, config_ids: &HashMap<String, String>) -> Result<Value> {
    let image = s["image"].as_str().ok_or_else(|| anyhow!("service {} has neither an image nor a build context specified: invalid compose project", name))?;
    let deploy = &s["deploy"];
    let mut cs = json!({"Image": image, "Labels": labels_with_ns(stack, &s["labels"])});
    if !s["command"].is_null() {
        cs["Args"] = json!(str_or_list(&s["command"]));
    }
    if !s["entrypoint"].is_null() {
        cs["Command"] = json!(str_or_list(&s["entrypoint"]));
    }
    let mut env: Vec<String> = Vec::new();
    for f in str_or_list(&s["env_file"]) {
        let text = std::fs::read_to_string(dir.join(&f)).with_context(|| format!("read env file {}", f))?;
        env.extend(text.lines().map(|l| l.trim()).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from));
    }
    let by_name = |k: &str| client_var(k).map(|v| format!("{}={}", k, v)).unwrap_or_else(|| k.to_string());
    match &s["environment"] {
        Value::Object(m) => env.extend(m.iter().map(|(k, v)| if v.is_null() { by_name(k) } else { format!("{}={}", k, scalar(v)) })),
        Value::Array(a) => env.extend(a.iter().map(scalar).map(|e| if e.contains('=') { e } else { by_name(&e) })),
        _ => {}
    }
    if !env.is_empty() {
        cs["Env"] = json!(env);
    }
    for (key, field) in [("hostname", "Hostname"), ("user", "User"), ("working_dir", "Dir"), ("stop_signal", "StopSignal")] {
        if let Some(v) = s[key].as_str() {
            cs[field] = json!(v);
        }
    }
    for (key, field) in [("tty", "TTY"), ("read_only", "ReadOnly"), ("stdin_open", "OpenStdin"), ("init", "Init")] {
        if let Some(v) = s[key].as_bool() {
            cs[field] = json!(v);
        }
    }
    if let Some(d) = dur_ns(&s["stop_grace_period"])? {
        cs["StopGracePeriod"] = json!(d);
    }
    let mut mounts = Vec::new();
    for v in s["volumes"].as_array().cloned().unwrap_or_default() {
        mounts.push(mount_spec(stack, &v, &doc["volumes"], dir)?);
    }
    for t in str_or_list(&s["tmpfs"]) {
        mounts.push(json!({"Type": "tmpfs", "Target": t}));
    }
    if !mounts.is_empty() {
        cs["Mounts"] = json!(mounts);
    }
    let secrets = file_refs(stack, "secrets", &s["secrets"], &doc["secrets"], secret_ids)?;
    if !secrets.is_empty() {
        cs["Secrets"] = json!(secrets);
    }
    let configs = file_refs(stack, "configs", &s["configs"], &doc["configs"], config_ids)?;
    if !configs.is_empty() {
        cs["Configs"] = json!(configs);
    }
    let hc = &s["healthcheck"];
    if hc["disable"].as_bool().unwrap_or(false) {
        cs["Healthcheck"] = json!({"Test": ["NONE"]});
    } else if !hc.is_null() {
        let test = match &hc["test"] {
            Value::String(t) => vec!["CMD-SHELL".to_string(), t.clone()],
            other => str_or_list(other),
        };
        let mut h = json!({"Test": test});
        for (key, field) in [("interval", "Interval"), ("timeout", "Timeout"), ("start_period", "StartPeriod")] {
            if let Some(d) = dur_ns(&hc[key])? {
                h[field] = json!(d);
            }
        }
        if let Some(r) = hc["retries"].as_u64() {
            h["Retries"] = json!(r);
        }
        cs["Healthcheck"] = h;
    }
    let dns = str_or_list(&s["dns"]);
    let dns_search = str_or_list(&s["dns_search"]);
    if !dns.is_empty() || !dns_search.is_empty() {
        cs["DNSConfig"] = json!({"Nameservers": dns, "Search": dns_search});
    }
    let hosts: Vec<String> = kv(&s["extra_hosts"], ':').into_iter().map(|(h, ip)| format!("{} {}", ip, h)).collect();
    if !hosts.is_empty() {
        cs["Hosts"] = json!(hosts);
    }
    for (key, field) in [("cap_add", "CapabilityAdd"), ("cap_drop", "CapabilityDrop")] {
        let v = str_or_list(&s[key]);
        if !v.is_empty() {
            cs[field] = json!(v);
        }
    }
    let sysctls = kv(&s["sysctls"], '=');
    if !sysctls.is_empty() {
        cs["Sysctls"] = json!(sysctls);
    }
    if let Some(u) = s["ulimits"].as_object() {
        cs["Ulimits"] = json!(u.iter().map(|(k, v)| if v.is_object() { json!({"Name": k, "Soft": v["soft"], "Hard": v["hard"]}) } else { json!({"Name": k, "Soft": v, "Hard": v}) }).collect::<Vec<_>>());
    }
    let mut tt = json!({"ContainerSpec": cs, "ForceUpdate": 0, "Runtime": "container"});
    let rp = &deploy["restart_policy"];
    let mut restart = json!({"Condition": rp["condition"].as_str().unwrap_or("any"), "MaxAttempts": rp["max_attempts"].as_u64().unwrap_or(0)});
    restart["Delay"] = json!(dur_ns(&rp["delay"])?.unwrap_or(5_000_000_000));
    if let Some(w) = dur_ns(&rp["window"])? {
        restart["Window"] = json!(w);
    }
    tt["RestartPolicy"] = restart;
    let res = &deploy["resources"];
    let mut resources = json!({});
    for (key, field) in [("limits", "Limits"), ("reservations", "Reservations")] {
        let r = &res[key];
        if r.is_null() {
            continue;
        }
        let mut o = json!({});
        if let Some(c) = r["cpus"].as_str().and_then(|c| c.parse::<f64>().ok()).or(r["cpus"].as_f64()) {
            o["NanoCPUs"] = json!((c * 1e9) as i64);
        }
        if let Some(m) = r["memory"].as_str() {
            o["MemoryBytes"] = json!(util::parse_bytes(m)?);
        }
        if let Some(p) = r["pids"].as_i64() {
            o["Pids"] = json!(p);
        }
        resources[field] = o;
    }
    tt["Resources"] = resources;
    let constraints = str_or_list(&deploy["placement"]["constraints"]);
    if !constraints.is_empty() {
        tt["Placement"] = json!({"Constraints": constraints});
    }
    let svc_networks: Vec<(String, Vec<String>)> = match &s["networks"] {
        Value::Array(a) => a.iter().map(|n| (scalar(n), vec![])).collect(),
        Value::Object(m) => m.iter().map(|(k, v)| (k.clone(), v["aliases"].as_array().map(|a| a.iter().map(scalar).collect()).unwrap_or_default())).collect(),
        _ => vec![("default".to_string(), vec![])],
    };
    let mut nets = Vec::new();
    for (n, mut aliases) in svc_networks {
        let def = if n == "default" { doc["networks"].get("default").cloned().unwrap_or(json!({})) } else { doc["networks"].get(&n).cloned().ok_or_else(|| anyhow!("undefined network {:?}", n))? };
        let def = if def.is_null() { json!({}) } else { def };
        aliases.push(name.to_string());
        nets.push(json!({"Target": resource_name(stack, &n, &def), "Aliases": aliases}));
    }
    tt["Networks"] = json!(nets);
    if let Some(l) = s["logging"].as_object() {
        tt["LogDriver"] = json!({"Name": l.get("driver").and_then(|d| d.as_str()).unwrap_or("json-file"), "Options": kv(l.get("options").unwrap_or(&Value::Null), '=')});
    }
    let mode = deploy["mode"].as_str().unwrap_or("replicated");
    let replicas = deploy["replicas"].as_u64().unwrap_or(1);
    let mode = match mode {
        "global" => json!({"Global": {}}),
        "replicated-job" => json!({"ReplicatedJob": {"MaxConcurrent": 1, "TotalCompletions": replicas}}),
        "global-job" => json!({"GlobalJob": {}}),
        _ => json!({"Replicated": {"Replicas": replicas}}),
    };
    let mut labels = labels_with_ns(stack, &deploy["labels"]);
    labels.insert("com.docker.stack.image".into(), image.to_string());
    let mut spec = json!({"Name": scoped(stack, name), "Labels": labels, "TaskTemplate": tt, "Mode": mode});
    let mut ports = Vec::new();
    for p in s["ports"].as_array().cloned().unwrap_or_default() {
        ports.extend(port_spec(&p)?);
    }
    spec["EndpointSpec"] = json!({"Mode": deploy["endpoint_mode"].as_str().unwrap_or("vip"), "Ports": ports});
    spec["UpdateConfig"] = update_cfg(&deploy["update_config"])?.unwrap_or(json!({"Parallelism": 1, "FailureAction": "pause", "Monitor": 5_000_000_000i64, "MaxFailureRatio": 0, "Order": "stop-first"}));
    spec["RollbackConfig"] = update_cfg(&deploy["rollback_config"])?.unwrap_or(json!({"Parallelism": 1, "FailureAction": "pause", "Monitor": 5_000_000_000i64, "MaxFailureRatio": 0, "Order": "stop-first"}));
    Ok(spec)
}

fn ns_filter(stack: &str) -> swarm::Filters {
    HashMap::from([("label".to_string(), vec![format!("{}={}", NS_LABEL, stack)])])
}

fn ensure_secrets(stack: &str, kind: &str, defs: &Value, dir: &Path, quiet: bool) -> Result<HashMap<String, String>> {
    let mut ids = HashMap::new();
    for (key, def) in defs.as_object().cloned().unwrap_or_default() {
        let name = resource_name(stack, &key, &def);
        if def["external"].as_bool().unwrap_or(false) {
            let s = swarm::secret(kind, &name).map_err(|_| anyhow!("{} not found: {}", &kind[..kind.len() - 1], name))?;
            ids.insert(name, s["ID"].as_str().unwrap_or_default().to_string());
            continue;
        }
        let data = if let Some(f) = def["file"].as_str() {
            std::fs::read(dir.join(f)).with_context(|| format!("read {} file {}", &kind[..kind.len() - 1], f))?
        } else if let Some(c) = def["content"].as_str() {
            c.as_bytes().to_vec()
        } else if let Some(e) = def["environment"].as_str() {
            client_var(e).unwrap_or_default().into_bytes()
        } else {
            bail!("{} {} has no file, content or environment source", &kind[..kind.len() - 1], key);
        };
        let labels = labels_with_ns(stack, &def["labels"]);
        match swarm::secret(kind, &name) {
            Ok(existing) => {
                if !quiet {
                    println!("Updating {} {}", &kind[..kind.len() - 1], name);
                }
                swarm::secret_update(kind, &name, existing["Version"]["Index"].as_u64(), &json!({"Name": name, "Labels": labels}))?;
                ids.insert(name, existing["ID"].as_str().unwrap_or_default().to_string());
            }
            Err(_) => {
                if !quiet {
                    println!("Creating {} {}", &kind[..kind.len() - 1], name);
                }
                let r = swarm::secret_create(kind, &json!({"Name": name, "Labels": labels, "Data": base64::engine::general_purpose::STANDARD.encode(&data)}))?;
                ids.insert(name, r["ID"].as_str().unwrap_or_default().to_string());
            }
        }
    }
    Ok(ids)
}

fn deploy(files: &[String], stack: &str, prune: bool, detach: bool, quiet: bool) -> Result<i32> {
    swarm::inspect()?;
    let (doc, dir) = load(files)?;
    let services = doc["services"].as_object().cloned().ok_or_else(|| anyhow!("compose file has no services"))?;
    let mut used_networks: Vec<String> = Vec::new();
    for s in services.values() {
        match &s["networks"] {
            Value::Array(a) => used_networks.extend(a.iter().map(scalar)),
            Value::Object(m) => used_networks.extend(m.keys().cloned()),
            _ => used_networks.push("default".into()),
        }
    }
    used_networks.sort();
    used_networks.dedup();
    for n in &used_networks {
        let def = doc["networks"].get(n).cloned().filter(|d| !d.is_null()).unwrap_or(json!({}));
        if n != "default" && doc["networks"].get(n).is_none() {
            bail!("service refers to undefined network {}: invalid compose project", n);
        }
        let name = resource_name(stack, n, &def);
        if def["external"].as_bool().unwrap_or(false) {
            if !swarm::network_exists(&name)? {
                bail!("network {:?} is declared as external, but could not be found. You need to create a swarm-scoped network before the stack is deployed", name);
            }
            continue;
        }
        if swarm::network_exists(&name)? {
            continue;
        }
        if !quiet {
            println!("Creating network {}", name);
        }
        let subnets: Vec<String> = def["ipam"]["config"].as_array().map(|a| a.iter().filter_map(|c| c["subnet"].as_str().map(String::from)).collect()).unwrap_or_default();
        swarm::network_create(&name, network::CreateNet {
            driver: def["driver"].as_str().unwrap_or("overlay").to_string(),
            subnets,
            labels: labels_with_ns(stack, &def["labels"]),
            options: kv(&def["driver_opts"], '='),
            attachable: def["attachable"].as_bool().unwrap_or(false),
            internal: def["internal"].as_bool().unwrap_or(false),
            ..Default::default()
        })?;
    }
    let secret_ids = ensure_secrets(stack, "secrets", &doc["secrets"], &dir, quiet)?;
    let config_ids = ensure_secrets(stack, "configs", &doc["configs"], &dir, quiet)?;
    let existing: BTreeMap<String, Value> = swarm::services(&ns_filter(stack), false)?.into_iter().map(|s| (s["Spec"]["Name"].as_str().unwrap_or_default().to_string(), s)).collect();
    let mut ids = Vec::new();
    for (name, s) in &services {
        let spec = service_spec(stack, name, s, &doc, &dir, &secret_ids, &config_ids)?;
        let full = scoped(stack, name);
        match existing.get(&full) {
            Some(cur) => {
                if !quiet {
                    println!("Updating service {} (id: {})", full, cur["ID"].as_str().unwrap_or_default());
                }
                swarm::service_update(&full, cur["Version"]["Index"].as_u64(), &spec, false)?;
                ids.push(cur["ID"].as_str().unwrap_or_default().to_string());
            }
            None => {
                if !quiet {
                    println!("Creating service {}", full);
                }
                let r = swarm::service_create(&spec)?;
                ids.push(r["ID"].as_str().unwrap_or_default().to_string());
            }
        }
    }
    if prune {
        for (full, cur) in &existing {
            if !services.keys().any(|k| scoped(stack, k) == *full) {
                if !quiet {
                    println!("Removing service {}", full);
                }
                swarm::service_remove(cur["ID"].as_str().unwrap_or_default())?;
            }
        }
    }
    if !detach {
        for id in ids {
            wait_converged(&id)?;
        }
    }
    Ok(0)
}

fn wait_converged(id: &str) -> Result<()> {
    for _ in 0..600 {
        let s = swarm::services(&HashMap::from([("id".to_string(), vec![id.to_string()])]), true)?;
        if let Some(s) = s.first() {
            let st = &s["ServiceStatus"];
            if st["RunningTasks"] == st["DesiredTasks"] {
                return Ok(());
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    bail!("timed out waiting for service {} to converge", id)
}

fn stacks() -> Result<BTreeMap<String, usize>> {
    let mut out: BTreeMap<String, usize> = BTreeMap::new();
    for s in swarm::services(&HashMap::new(), false)? {
        if let Some(ns) = s["Spec"]["Labels"][NS_LABEL].as_str() {
            *out.entry(ns.to_string()).or_default() += 1;
        }
    }
    Ok(out)
}

fn remove(stack: &str) -> Result<bool> {
    let svcs = swarm::services(&ns_filter(stack), false)?;
    let secrets = swarm::secrets("secrets", &ns_filter(stack))?;
    let configs = swarm::secrets("configs", &ns_filter(stack))?;
    let nets = swarm::networks_labelled(NS_LABEL, stack)?;
    if svcs.is_empty() && secrets.is_empty() && configs.is_empty() && nets.is_empty() {
        println!("Nothing found in stack: {}", stack);
        return Ok(true);
    }
    let mut ok = true;
    let mut report = |what: &str, name: &str, r: Result<()>| {
        println!("Removing {} {}", what, name);
        if let Err(e) = r {
            eprintln!("Failed to remove {} {}: {}", what, name, crate::runtime::error_message(&e));
            ok = false;
        }
    };
    for s in &svcs {
        report("service", s["Spec"]["Name"].as_str().unwrap_or_default(), swarm::service_remove(s["ID"].as_str().unwrap_or_default()));
    }
    for s in &secrets {
        report("secret", s["Spec"]["Name"].as_str().unwrap_or_default(), swarm::secret_remove("secrets", s["ID"].as_str().unwrap_or_default()));
    }
    for s in &configs {
        report("config", s["Spec"]["Name"].as_str().unwrap_or_default(), swarm::secret_remove("configs", s["ID"].as_str().unwrap_or_default()));
    }
    for n in &nets {
        report("network", n, swarm::network_remove(n));
    }
    Ok(ok)
}

pub fn cmd_stack(c: StackCmd) -> Result<i32> {
    match c {
        StackCmd::Deploy { compose_file, prune, detach, quiet, stack, .. } => deploy(&compose_file, &stack, prune, detach, quiet),
        StackCmd::Ls { format: fmt } => {
            swarm::inspect()?;
            let rows: Vec<Value> = stacks()?.into_iter().map(|(n, c)| json!({"Name": n, "Services": c})).collect();
            let f = fmt.as_deref().unwrap_or("table {{.Name}}\t{{.Services}}");
            print!("{}", format::list_output(f, &rows, &[("Name", "NAME"), ("Services", "SERVICES")], fmt.is_none().then_some("No stacks. See fast-docker stack deploy --help."))?);
            Ok(0)
        }
        StackCmd::Ps { quiet, no_trunc, filter, format: fmt, stack } => {
            let mut args = filter;
            args.push(format!("label={}={}", NS_LABEL, stack));
            let mut ps_filter: Vec<String> = args;
            ps_filter.retain(|f| !f.is_empty());
            let tasks = crate::swarm_cli::task_list(&ps_filter)?;
            if tasks.is_empty() {
                eprintln!("nothing found in stack: {}", stack);
                return Ok(1);
            }
            crate::swarm_cli::print_task_list(tasks, quiet, no_trunc, fmt)
        }
        StackCmd::Services { quiet, format: fmt, filter, stack } => {
            let mut f = filter;
            f.push(format!("label={}={}", NS_LABEL, stack));
            if swarm::services(&crate::swarm_cli::parse_filters(&f), false)?.is_empty() {
                eprintln!("Nothing found in stack: {}", stack);
                return Ok(0);
            }
            crate::swarm_cli::cmd_service(crate::swarm_cli::ServiceCmd::Ls { quiet, format: fmt, filter: f })
        }
        StackCmd::Rm { stacks, .. } => {
            swarm::inspect()?;
            let mut code = 0;
            for s in stacks {
                if !remove(&s)? {
                    code = 1;
                }
            }
            Ok(code)
        }
    }
}

#[cfg(test)]
#[path = "bug_pbt/stack_g9.rs"]
mod bug_pbt_g9;
