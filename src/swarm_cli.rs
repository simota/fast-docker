use crate::health::parse_duration;
use crate::{engine_swarm as swarm, format, util};
use anyhow::{anyhow, bail, Result};
use base64::Engine;
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::time::Duration;

#[derive(Subcommand)]
#[command(defer = true)]
pub enum SwarmCmd {
    Init {
        #[arg(long = "advertise-addr")]
        advertise_addr: Option<String>,
        #[arg(long = "listen-addr")]
        listen_addr: Option<String>,
        #[arg(long)]
        availability: Option<String>,
        #[arg(long = "default-addr-pool")]
        default_addr_pool: Vec<String>,
        #[arg(long = "task-history-limit")]
        task_history_limit: Option<i64>,
        #[arg(long = "force-new-cluster")]
        force_new_cluster: bool,
        #[arg(long)]
        autolock: bool,
        #[arg(long = "cert-expiry")]
        cert_expiry: Option<String>,
    },
    Join {
        #[arg(long)]
        token: Option<String>,
        #[arg(long = "advertise-addr")]
        advertise_addr: Option<String>,
        #[arg(long = "listen-addr")]
        listen_addr: Option<String>,
        #[arg(long)]
        availability: Option<String>,
        addr: Option<String>,
    },
    #[command(name = "join-token")]
    JoinToken {
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(long)]
        rotate: bool,
        role: String,
    },
    Leave {
        #[arg(short = 'f', long)]
        force: bool,
    },
    Update {
        #[arg(long = "task-history-limit")]
        task_history_limit: Option<i64>,
        #[arg(long, num_args = 0..=1, default_missing_value = "true")]
        autolock: Option<bool>,
        #[arg(long = "cert-expiry")]
        cert_expiry: Option<String>,
        #[arg(long = "dispatcher-heartbeat")]
        dispatcher_heartbeat: Option<String>,
        #[arg(long = "max-snapshots")]
        max_snapshots: Option<u64>,
        #[arg(long = "snapshot-interval")]
        snapshot_interval: Option<u64>,
    },
    #[command(name = "unlock-key")]
    UnlockKey {
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(long)]
        rotate: bool,
    },
    Unlock,
    Ca {
        #[arg(long)]
        rotate: bool,
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(short = 'd', long)]
        detach: bool,
        #[arg(long = "cert-expiry")]
        cert_expiry: Option<String>,
        #[arg(long = "ca-cert")]
        ca_cert: Option<String>,
        #[arg(long = "ca-key")]
        ca_key: Option<String>,
        #[arg(long = "external-ca")]
        external_ca: Option<String>,
    },
}

#[derive(Subcommand)]
#[command(defer = true)]
pub enum NodeCmd {
    #[command(visible_alias = "list")]
    Ls {
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(short = 'f', long)]
        filter: Vec<String>,
    },
    Inspect {
        #[arg(short = 'f', long)]
        format: Option<String>,
        #[arg(long)]
        pretty: bool,
        nodes: Vec<String>,
    },
    Update {
        #[arg(long)]
        availability: Option<String>,
        #[arg(long = "label-add")]
        label_add: Vec<String>,
        #[arg(long = "label-rm")]
        label_rm: Vec<String>,
        #[arg(long)]
        role: Option<String>,
        node: String,
    },
    Promote {
        nodes: Vec<String>,
    },
    Demote {
        nodes: Vec<String>,
    },
    #[command(visible_alias = "remove")]
    Rm {
        #[arg(short = 'f', long)]
        force: bool,
        nodes: Vec<String>,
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
        nodes: Vec<String>,
    },
}

#[derive(Args, Default)]
pub struct ServiceOpts {
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    replicas: Option<u64>,
    #[arg(long)]
    mode: Option<String>,
    #[arg(long = "max-concurrent")]
    max_concurrent: Option<u64>,
    #[arg(short = 'e', long)]
    env: Vec<String>,
    #[arg(short = 'l', long)]
    label: Vec<String>,
    #[arg(long = "container-label")]
    container_label: Vec<String>,
    #[arg(short = 'p', long)]
    publish: Vec<String>,
    #[arg(long)]
    network: Vec<String>,
    #[arg(long)]
    mount: Vec<String>,
    #[arg(long)]
    secret: Vec<String>,
    #[arg(long)]
    config: Vec<String>,
    #[arg(long)]
    constraint: Vec<String>,
    #[arg(long = "restart-condition")]
    restart_condition: Option<String>,
    #[arg(long = "restart-delay")]
    restart_delay: Option<String>,
    #[arg(long = "restart-max-attempts")]
    restart_max_attempts: Option<u64>,
    #[arg(long = "restart-window")]
    restart_window: Option<String>,
    #[arg(long = "update-parallelism")]
    update_parallelism: Option<u64>,
    #[arg(long = "update-delay")]
    update_delay: Option<String>,
    #[arg(long = "update-failure-action")]
    update_failure_action: Option<String>,
    #[arg(long = "update-monitor")]
    update_monitor: Option<String>,
    #[arg(long = "update-order")]
    update_order: Option<String>,
    #[arg(long = "rollback-parallelism")]
    rollback_parallelism: Option<u64>,
    #[arg(long = "rollback-delay")]
    rollback_delay: Option<String>,
    #[arg(long = "rollback-failure-action")]
    rollback_failure_action: Option<String>,
    #[arg(long = "rollback-monitor")]
    rollback_monitor: Option<String>,
    #[arg(long = "rollback-order")]
    rollback_order: Option<String>,
    #[arg(long = "health-cmd")]
    health_cmd: Option<String>,
    #[arg(long = "health-interval")]
    health_interval: Option<String>,
    #[arg(long = "health-timeout")]
    health_timeout: Option<String>,
    #[arg(long = "health-retries")]
    health_retries: Option<i64>,
    #[arg(long = "health-start-period")]
    health_start_period: Option<String>,
    #[arg(long = "no-healthcheck")]
    no_healthcheck: bool,
    #[arg(long = "limit-cpu")]
    limit_cpu: Option<f64>,
    #[arg(long = "limit-memory")]
    limit_memory: Option<String>,
    #[arg(long = "limit-pids")]
    limit_pids: Option<i64>,
    #[arg(long = "reserve-cpu")]
    reserve_cpu: Option<f64>,
    #[arg(long = "reserve-memory")]
    reserve_memory: Option<String>,
    #[arg(long)]
    entrypoint: Option<String>,
    #[arg(short = 'w', long)]
    workdir: Option<String>,
    #[arg(short = 'u', long)]
    user: Option<String>,
    #[arg(long)]
    hostname: Option<String>,
    #[arg(long = "stop-grace-period")]
    stop_grace_period: Option<String>,
    #[arg(long = "stop-signal")]
    stop_signal: Option<String>,
    #[arg(long)]
    init: bool,
    #[arg(short = 't', long)]
    tty: bool,
    #[arg(long = "read-only")]
    read_only: bool,
    #[arg(long)]
    dns: Vec<String>,
    #[arg(long = "dns-search")]
    dns_search: Vec<String>,
    #[arg(long)]
    host: Vec<String>,
    #[arg(long)]
    group: Vec<String>,
    #[arg(long = "cap-add")]
    cap_add: Vec<String>,
    #[arg(long = "cap-drop")]
    cap_drop: Vec<String>,
    #[arg(long)]
    sysctl: Vec<String>,
    #[arg(long)]
    ulimit: Vec<String>,
    #[arg(long = "log-driver")]
    log_driver: Option<String>,
    #[arg(long = "log-opt")]
    log_opt: Vec<String>,
    #[arg(long = "endpoint-mode")]
    endpoint_mode: Option<String>,
    #[arg(short = 'd', long)]
    detach: bool,
    #[arg(short = 'q', long)]
    quiet: bool,
    #[arg(long = "with-registry-auth")]
    with_registry_auth: bool,
    #[arg(long = "no-resolve-image")]
    no_resolve_image: bool,
}

#[derive(Args, Default)]
pub struct UpdateOpts {
    #[arg(long)]
    image: Option<String>,
    #[arg(long)]
    args: Option<String>,
    #[arg(long = "env-add")]
    env_add: Vec<String>,
    #[arg(long = "env-rm")]
    env_rm: Vec<String>,
    #[arg(long = "label-add")]
    label_add: Vec<String>,
    #[arg(long = "label-rm")]
    label_rm: Vec<String>,
    #[arg(long = "container-label-add")]
    container_label_add: Vec<String>,
    #[arg(long = "container-label-rm")]
    container_label_rm: Vec<String>,
    #[arg(long = "publish-add")]
    publish_add: Vec<String>,
    #[arg(long = "publish-rm")]
    publish_rm: Vec<String>,
    #[arg(long = "network-add")]
    network_add: Vec<String>,
    #[arg(long = "network-rm")]
    network_rm: Vec<String>,
    #[arg(long = "mount-add")]
    mount_add: Vec<String>,
    #[arg(long = "mount-rm")]
    mount_rm: Vec<String>,
    #[arg(long = "secret-add")]
    secret_add: Vec<String>,
    #[arg(long = "secret-rm")]
    secret_rm: Vec<String>,
    #[arg(long = "config-add")]
    config_add: Vec<String>,
    #[arg(long = "config-rm")]
    config_rm: Vec<String>,
    #[arg(long = "constraint-add")]
    constraint_add: Vec<String>,
    #[arg(long = "constraint-rm")]
    constraint_rm: Vec<String>,
    #[arg(long)]
    force: bool,
    #[arg(long)]
    rollback: bool,
}

#[derive(Subcommand)]
#[command(defer = true)]
pub enum ServiceCmd {
    Create {
        #[command(flatten)]
        opts: Box<ServiceOpts>,
        image: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    #[command(visible_alias = "list")]
    Ls {
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(short = 'f', long)]
        filter: Vec<String>,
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
        services: Vec<String>,
    },
    Inspect {
        #[arg(short = 'f', long)]
        format: Option<String>,
        #[arg(long)]
        pretty: bool,
        services: Vec<String>,
    },
    Logs {
        #[arg(short = 'f', long)]
        follow: bool,
        #[arg(short = 'n', long)]
        tail: Option<String>,
        #[arg(short = 't', long)]
        timestamps: bool,
        #[arg(long = "no-task-ids")]
        no_task_ids: bool,
        #[arg(long)]
        raw: bool,
        service: String,
    },
    #[command(visible_alias = "remove")]
    Rm {
        services: Vec<String>,
    },
    Scale {
        #[arg(short = 'd', long)]
        detach: bool,
        pairs: Vec<String>,
    },
    Update {
        #[command(flatten)]
        opts: Box<ServiceOpts>,
        #[command(flatten)]
        upd: Box<UpdateOpts>,
        service: String,
    },
    Rollback {
        #[arg(short = 'd', long)]
        detach: bool,
        #[arg(short = 'q', long)]
        quiet: bool,
        service: String,
    },
}

#[derive(Subcommand)]
#[command(defer = true)]
pub enum SecretCmd {
    Create {
        #[arg(short = 'l', long)]
        label: Vec<String>,
        name: String,
        file: Option<String>,
    },
    #[command(visible_alias = "list")]
    Ls {
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(short = 'f', long)]
        filter: Vec<String>,
    },
    Inspect {
        #[arg(short = 'f', long)]
        format: Option<String>,
        #[arg(long)]
        pretty: bool,
        names: Vec<String>,
    },
    #[command(visible_alias = "remove")]
    Rm {
        names: Vec<String>,
    },
}

pub fn parse_filters(list: &[String]) -> swarm::Filters {
    let mut f: swarm::Filters = HashMap::new();
    for item in list {
        let (k, v) = item.split_once('=').unwrap_or((item, ""));
        f.entry(k.to_string()).or_default().push(v.to_string());
    }
    f
}

fn kv_map(items: &[String]) -> BTreeMap<String, String> {
    items.iter().map(|i| i.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())).unwrap_or((i.clone(), String::new()))).collect()
}

fn dur(s: &Option<String>) -> Result<Option<i64>> {
    s.as_deref().map(parse_duration).transpose()
}

fn short(id: &str) -> String {
    id.chars().take(12).collect()
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

fn csv_kv(spec: &str) -> BTreeMap<String, String> {
    spec.split(',').map(|kv| kv.split_once('=').map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).unwrap_or((kv.trim().to_string(), String::new()))).collect()
}

fn parse_port(spec: &str) -> Result<Value> {
    if spec.contains('=') {
        let m = csv_kv(spec);
        let target: u64 = m.get("target").ok_or_else(|| anyhow!("invalid publish spec {:?}: target is required", spec))?.parse()?;
        let published: u64 = m.get("published").map(|p| p.parse()).transpose()?.unwrap_or(0);
        return Ok(json!({"Protocol": m.get("protocol").cloned().unwrap_or_else(|| "tcp".into()), "TargetPort": target, "PublishedPort": published, "PublishMode": m.get("mode").cloned().unwrap_or_else(|| "ingress".into())}));
    }
    let (ports, proto) = spec.split_once('/').unwrap_or((spec, "tcp"));
    let (published, target) = match ports.split_once(':') {
        Some((p, t)) => (p.parse::<u64>()?, t.parse::<u64>()?),
        None => (0, ports.parse::<u64>()?),
    };
    Ok(json!({"Protocol": proto, "TargetPort": target, "PublishedPort": published, "PublishMode": "ingress"}))
}

fn parse_network(spec: &str) -> Value {
    if spec.contains('=') {
        let m = csv_kv(spec);
        let mut v = json!({"Target": m.get("name").cloned().unwrap_or_default()});
        if let Some(a) = m.get("alias") {
            v["Aliases"] = json!([a]);
        }
        v
    } else {
        json!({"Target": spec})
    }
}

fn parse_mount(spec: &str) -> Value {
    let m = csv_kv(spec);
    let mut v = json!({"Type": m.get("type").cloned().unwrap_or_else(|| "volume".into()), "Target": m.get("target").or(m.get("dst")).or(m.get("destination")).cloned().unwrap_or_default()});
    if let Some(s) = m.get("source").or(m.get("src")) {
        v["Source"] = json!(s);
    }
    if m.contains_key("readonly") || m.contains_key("ro") {
        let val = m.get("readonly").or(m.get("ro")).cloned().unwrap_or_default();
        v["ReadOnly"] = json!(val.is_empty() || val == "true" || val == "1");
    }
    if let Some(sz) = m.get("tmpfs-size").and_then(|s| util::parse_bytes(s).ok()) {
        v["TmpfsOptions"] = json!({"SizeBytes": sz});
    }
    v
}

fn file_ref(kind: &str, spec: &str) -> Result<Value> {
    let m = if spec.contains('=') { csv_kv(spec) } else { BTreeMap::from([("source".to_string(), spec.to_string())]) };
    let source = m.get("source").or(m.get("src")).cloned().ok_or_else(|| anyhow!("invalid {} spec {:?}", &kind[..kind.len() - 1], spec))?;
    let obj = swarm::secret(kind, &source)?;
    let default_target = if kind == "secrets" { source.clone() } else { format!("/{}", source) };
    let target = m.get("target").or(m.get("dst")).cloned().unwrap_or(default_target);
    let mode = m.get("mode").map(|s| u64::from_str_radix(s.trim_start_matches("0o"), 8)).transpose()?.unwrap_or(0o444);
    let file = json!({"Name": target, "UID": m.get("uid").cloned().unwrap_or_else(|| "0".into()), "GID": m.get("gid").cloned().unwrap_or_else(|| "0".into()), "Mode": mode});
    Ok(if kind == "secrets" {
        json!({"File": file, "SecretID": obj["ID"], "SecretName": obj["Spec"]["Name"]})
    } else {
        json!({"File": file, "ConfigID": obj["ID"], "ConfigName": obj["Spec"]["Name"]})
    })
}

fn set(v: &mut Value, path: &[&str], val: Value) {
    let mut cur = v;
    for (i, k) in path.iter().enumerate() {
        if !cur.is_object() {
            *cur = json!({});
        }
        if i + 1 == path.len() {
            cur[*k] = val;
            return;
        }
        if cur.get(*k).map(|x| !x.is_object()).unwrap_or(true) {
            cur[*k] = json!({});
        }
        cur = cur.get_mut(*k).unwrap();
    }
}

fn update_config(spec: &mut Value, key: &str, par: Option<u64>, delay: &Option<String>, action: &Option<String>, monitor: &Option<String>, order: &Option<String>) -> Result<()> {
    if spec[key].is_null() {
        spec[key] = json!({"Parallelism": 1, "FailureAction": "pause", "Monitor": 5_000_000_000i64, "MaxFailureRatio": 0, "Order": "stop-first"});
    }
    if let Some(p) = par {
        spec[key]["Parallelism"] = json!(p);
    }
    if let Some(d) = dur(delay)? {
        spec[key]["Delay"] = json!(d);
    }
    if let Some(a) = action {
        spec[key]["FailureAction"] = json!(a);
    }
    if let Some(m) = dur(monitor)? {
        spec[key]["Monitor"] = json!(m);
    }
    if let Some(o) = order {
        spec[key]["Order"] = json!(o);
    }
    Ok(())
}

fn apply_opts(spec: &mut Value, o: &ServiceOpts, creating: bool) -> Result<()> {
    let cs = ["TaskTemplate", "ContainerSpec"];
    if let Some(n) = &o.name {
        spec["Name"] = json!(n);
    }
    if creating {
        let mode = o.mode.as_deref().unwrap_or("replicated");
        spec["Mode"] = match mode {
            "replicated" => json!({"Replicated": {"Replicas": o.replicas.unwrap_or(1)}}),
            "global" => json!({"Global": {}}),
            "replicated-job" => json!({"ReplicatedJob": {"MaxConcurrent": o.max_concurrent.unwrap_or(1), "TotalCompletions": o.replicas.unwrap_or(1)}}),
            "global-job" => json!({"GlobalJob": {}}),
            other => bail!("invalid replicated mode {:?}", other),
        };
        let labels: BTreeMap<String, String> = kv_map(&o.label);
        spec["Labels"] = json!(labels);
        set(spec, &[cs[0], cs[1], "Labels"], json!(kv_map(&o.container_label)));
        if !o.env.is_empty() {
            set(spec, &[cs[0], cs[1], "Env"], json!(o.env));
        }
        if !o.publish.is_empty() {
            let ports: Vec<Value> = o.publish.iter().map(|p| parse_port(p)).collect::<Result<_>>()?;
            set(spec, &["EndpointSpec", "Ports"], json!(ports));
        }
        if !o.network.is_empty() {
            set(spec, &["TaskTemplate", "Networks"], json!(o.network.iter().map(|n| parse_network(n)).collect::<Vec<_>>()));
        }
        if !o.mount.is_empty() {
            set(spec, &[cs[0], cs[1], "Mounts"], json!(o.mount.iter().map(|m| parse_mount(m)).collect::<Vec<_>>()));
        }
        if !o.secret.is_empty() {
            set(spec, &[cs[0], cs[1], "Secrets"], json!(o.secret.iter().map(|s| file_ref("secrets", s)).collect::<Result<Vec<_>>>()?));
        }
        if !o.config.is_empty() {
            set(spec, &[cs[0], cs[1], "Configs"], json!(o.config.iter().map(|s| file_ref("configs", s)).collect::<Result<Vec<_>>>()?));
        }
        if !o.constraint.is_empty() {
            set(spec, &["TaskTemplate", "Placement", "Constraints"], json!(o.constraint));
        }
        update_config(spec, "UpdateConfig", o.update_parallelism, &o.update_delay, &o.update_failure_action, &o.update_monitor, &o.update_order)?;
        update_config(spec, "RollbackConfig", o.rollback_parallelism, &o.rollback_delay, &o.rollback_failure_action, &o.rollback_monitor, &o.rollback_order)?;
        set(spec, &["TaskTemplate", "RestartPolicy"], json!({"Condition": "any", "Delay": 5_000_000_000i64, "MaxAttempts": 0}));
    } else {
        if let Some(r) = o.replicas {
            if spec["Mode"].get("Replicated").is_none() {
                bail!("replicas can only be used with replicated mode");
            }
            spec["Mode"]["Replicated"]["Replicas"] = json!(r);
        }
        if !o.env.is_empty() {
            let mut env: Vec<String> = spec[cs[0]][cs[1]]["Env"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            env.extend(o.env.iter().cloned());
            set(spec, &[cs[0], cs[1], "Env"], json!(env));
        }
        if o.update_parallelism.is_some() || o.update_delay.is_some() || o.update_failure_action.is_some() || o.update_monitor.is_some() || o.update_order.is_some() {
            update_config(spec, "UpdateConfig", o.update_parallelism, &o.update_delay, &o.update_failure_action, &o.update_monitor, &o.update_order)?;
        }
        if o.rollback_parallelism.is_some() || o.rollback_delay.is_some() || o.rollback_failure_action.is_some() || o.rollback_monitor.is_some() || o.rollback_order.is_some() {
            update_config(spec, "RollbackConfig", o.rollback_parallelism, &o.rollback_delay, &o.rollback_failure_action, &o.rollback_monitor, &o.rollback_order)?;
        }
    }
    if let Some(c) = &o.restart_condition {
        set(spec, &["TaskTemplate", "RestartPolicy", "Condition"], json!(c));
    }
    if let Some(d) = dur(&o.restart_delay)? {
        set(spec, &["TaskTemplate", "RestartPolicy", "Delay"], json!(d));
    }
    if let Some(m) = o.restart_max_attempts {
        set(spec, &["TaskTemplate", "RestartPolicy", "MaxAttempts"], json!(m));
    }
    if let Some(w) = dur(&o.restart_window)? {
        set(spec, &["TaskTemplate", "RestartPolicy", "Window"], json!(w));
    }
    if o.no_healthcheck {
        set(spec, &[cs[0], cs[1], "Healthcheck"], json!({"Test": ["NONE"]}));
    } else if o.health_cmd.is_some() || o.health_interval.is_some() {
        let mut h = spec[cs[0]][cs[1]]["Healthcheck"].clone();
        if !h.is_object() {
            h = json!({});
        }
        if let Some(c) = &o.health_cmd {
            h["Test"] = json!(["CMD-SHELL", c]);
        }
        for (k, v) in [("Interval", &o.health_interval), ("Timeout", &o.health_timeout), ("StartPeriod", &o.health_start_period)] {
            if let Some(d) = dur(v)? {
                h[k] = json!(d);
            }
        }
        if let Some(r) = o.health_retries {
            h["Retries"] = json!(r);
        }
        set(spec, &[cs[0], cs[1], "Healthcheck"], h);
    }
    if let Some(c) = o.limit_cpu {
        set(spec, &["TaskTemplate", "Resources", "Limits", "NanoCPUs"], json!((c * 1e9) as i64));
    }
    if let Some(m) = &o.limit_memory {
        set(spec, &["TaskTemplate", "Resources", "Limits", "MemoryBytes"], json!(util::parse_bytes(m)?));
    }
    if let Some(p) = o.limit_pids {
        set(spec, &["TaskTemplate", "Resources", "Limits", "Pids"], json!(p));
    }
    if let Some(c) = o.reserve_cpu {
        set(spec, &["TaskTemplate", "Resources", "Reservations", "NanoCPUs"], json!((c * 1e9) as i64));
    }
    if let Some(m) = &o.reserve_memory {
        set(spec, &["TaskTemplate", "Resources", "Reservations", "MemoryBytes"], json!(util::parse_bytes(m)?));
    }
    if let Some(e) = &o.entrypoint {
        set(spec, &[cs[0], cs[1], "Command"], json!(crate::build::split_words(e)));
    }
    for (k, v) in [("Dir", &o.workdir), ("User", &o.user), ("Hostname", &o.hostname), ("StopSignal", &o.stop_signal)] {
        if let Some(v) = v {
            set(spec, &[cs[0], cs[1], k], json!(v));
        }
    }
    if let Some(d) = dur(&o.stop_grace_period)? {
        set(spec, &[cs[0], cs[1], "StopGracePeriod"], json!(d));
    }
    if o.init {
        set(spec, &[cs[0], cs[1], "Init"], json!(true));
    }
    if o.tty {
        set(spec, &[cs[0], cs[1], "TTY"], json!(true));
    }
    if o.read_only {
        set(spec, &[cs[0], cs[1], "ReadOnly"], json!(true));
    }
    if !o.dns.is_empty() || !o.dns_search.is_empty() {
        set(spec, &[cs[0], cs[1], "DNSConfig"], json!({"Nameservers": o.dns, "Search": o.dns_search}));
    }
    if !o.host.is_empty() {
        let hosts: Vec<String> = o.host.iter().map(|h| h.split_once(':').map(|(n, ip)| format!("{} {}", ip, n)).unwrap_or_else(|| h.clone())).collect();
        set(spec, &[cs[0], cs[1], "Hosts"], json!(hosts));
    }
    for (k, v) in [("Groups", &o.group), ("CapabilityAdd", &o.cap_add), ("CapabilityDrop", &o.cap_drop)] {
        if !v.is_empty() {
            set(spec, &[cs[0], cs[1], k], json!(v));
        }
    }
    if !o.sysctl.is_empty() {
        set(spec, &[cs[0], cs[1], "Sysctls"], json!(kv_map(&o.sysctl)));
    }
    if !o.ulimit.is_empty() {
        let mut ul = Vec::new();
        for u in &o.ulimit {
            let (n, v) = u.split_once('=').ok_or_else(|| anyhow!("invalid ulimit {:?}", u))?;
            let (s, h) = v.split_once(':').unwrap_or((v, v));
            ul.push(json!({"Name": n, "Soft": s.parse::<i64>()?, "Hard": h.parse::<i64>()?}));
        }
        set(spec, &[cs[0], cs[1], "Ulimits"], json!(ul));
    }
    if let Some(d) = &o.log_driver {
        set(spec, &["TaskTemplate", "LogDriver"], json!({"Name": d, "Options": kv_map(&o.log_opt)}));
    }
    if let Some(m) = &o.endpoint_mode {
        set(spec, &["EndpointSpec", "Mode"], json!(m));
    }
    Ok(())
}

fn list_strs(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

fn apply_update(spec: &mut Value, u: &UpdateOpts) -> Result<()> {
    let cs = ["TaskTemplate", "ContainerSpec"];
    if let Some(i) = &u.image {
        set(spec, &[cs[0], cs[1], "Image"], json!(i));
    }
    if let Some(a) = &u.args {
        set(spec, &[cs[0], cs[1], "Args"], json!(crate::build::split_words(a)));
    }
    if !u.env_add.is_empty() || !u.env_rm.is_empty() {
        let mut env = list_strs(&spec[cs[0]][cs[1]]["Env"]);
        env.retain(|e| {
            let k = e.split('=').next().unwrap_or_default();
            !u.env_rm.iter().any(|r| r == k) && !u.env_add.iter().any(|a| a.split('=').next() == Some(k))
        });
        env.extend(u.env_add.iter().cloned());
        set(spec, &[cs[0], cs[1], "Env"], json!(env));
    }
    for (path, add, rm) in [(&["Labels"][..], &u.label_add, &u.label_rm), (&[cs[0], cs[1], "Labels"][..], &u.container_label_add, &u.container_label_rm)] {
        if add.is_empty() && rm.is_empty() {
            continue;
        }
        let mut cur = spec.pointer(&format!("/{}", path.join("/"))).cloned().unwrap_or(json!({}));
        if !cur.is_object() {
            cur = json!({});
        }
        for r in rm {
            cur.as_object_mut().unwrap().remove(r);
        }
        for (k, v) in kv_map(add) {
            cur[k] = json!(v);
        }
        set(spec, path, cur);
    }
    if !u.publish_add.is_empty() || !u.publish_rm.is_empty() {
        let mut ports = spec["EndpointSpec"]["Ports"].as_array().cloned().unwrap_or_default();
        for r in &u.publish_rm {
            let t: u64 = r.split(['/', ':']).next_back().and_then(|x| x.parse().ok()).unwrap_or(0);
            ports.retain(|p| p["TargetPort"].as_u64() != Some(t) && p["PublishedPort"].as_u64() != Some(t));
        }
        for a in &u.publish_add {
            ports.push(parse_port(a)?);
        }
        set(spec, &["EndpointSpec", "Ports"], json!(ports));
    }
    if !u.network_add.is_empty() || !u.network_rm.is_empty() {
        let mut nets = spec["TaskTemplate"]["Networks"].as_array().cloned().unwrap_or_default();
        for r in &u.network_rm {
            let id = crate::network::find(r).map(|n| n.id).unwrap_or_else(|_| r.clone());
            nets.retain(|n| n["Target"] != id.as_str() && n["Target"] != r.as_str());
        }
        nets.extend(u.network_add.iter().map(|n| parse_network(n)));
        set(spec, &["TaskTemplate", "Networks"], json!(nets));
    }
    if !u.mount_add.is_empty() || !u.mount_rm.is_empty() {
        let mut mounts = spec[cs[0]][cs[1]]["Mounts"].as_array().cloned().unwrap_or_default();
        mounts.retain(|m| !u.mount_rm.iter().any(|r| m["Target"] == r.as_str()));
        mounts.extend(u.mount_add.iter().map(|m| parse_mount(m)));
        set(spec, &[cs[0], cs[1], "Mounts"], json!(mounts));
    }
    for (kind, field, name_key, add, rm) in [("secrets", "Secrets", "SecretName", &u.secret_add, &u.secret_rm), ("configs", "Configs", "ConfigName", &u.config_add, &u.config_rm)] {
        if add.is_empty() && rm.is_empty() {
            continue;
        }
        let mut refs = spec[cs[0]][cs[1]][field].as_array().cloned().unwrap_or_default();
        refs.retain(|r| !rm.iter().any(|x| r[name_key] == x.as_str()));
        for a in add {
            refs.push(file_ref(kind, a)?);
        }
        set(spec, &[cs[0], cs[1], field], json!(refs));
    }
    if !u.constraint_add.is_empty() || !u.constraint_rm.is_empty() {
        let mut cons = list_strs(&spec["TaskTemplate"]["Placement"]["Constraints"]);
        cons.retain(|c| !u.constraint_rm.contains(c));
        cons.extend(u.constraint_add.iter().cloned());
        set(spec, &["TaskTemplate", "Placement", "Constraints"], json!(cons));
    }
    if u.force {
        let n = spec["TaskTemplate"]["ForceUpdate"].as_u64().unwrap_or(0) + 1;
        set(spec, &["TaskTemplate", "ForceUpdate"], json!(n));
    }
    Ok(())
}

fn converge(id: &str, quiet: bool) -> Result<()> {
    let mut last = String::new();
    for _ in 0..600 {
        let svc = swarm::services(&HashMap::from([("id".to_string(), vec![id.to_string()])]), true)?.into_iter().next().ok_or_else(|| anyhow!("service {} not found", id))?;
        let st = &svc["ServiceStatus"];
        let job = svc["Spec"]["Mode"].get("ReplicatedJob").is_some() || svc["Spec"]["Mode"].get("GlobalJob").is_some();
        let (running, desired) = (st["RunningTasks"].as_u64().unwrap_or(0), st["DesiredTasks"].as_u64().unwrap_or(0));
        let update = svc["UpdateStatus"]["State"].as_str().unwrap_or("");
        if update == "paused" || update == "rollback_paused" {
            bail!("service update paused: {}", svc["UpdateStatus"]["Message"].as_str().unwrap_or_default());
        }
        let line = if job {
            let total = svc["Spec"]["Mode"]["ReplicatedJob"]["TotalCompletions"].as_u64().unwrap_or(1);
            format!("job progress: {} out of {} complete", st["CompletedTasks"].as_u64().unwrap_or(0), total)
        } else {
            format!("overall progress: {} out of {} tasks", running, desired)
        };
        if !quiet && line != last {
            println!("{}", line);
            last = line;
        }
        let done = if job {
            st["CompletedTasks"].as_u64().unwrap_or(0) >= svc["Spec"]["Mode"]["ReplicatedJob"]["TotalCompletions"].as_u64().unwrap_or(1)
        } else {
            running == desired && !matches!(update, "updating" | "rollback_started")
        };
        if done {
            if !quiet {
                println!("{}", if job { "job complete".to_string() } else { format!("verify: Service {} converged", id) });
            }
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    bail!("timed out waiting for service {} to converge", id)
}

fn node_name(id: &str) -> String {
    swarm::node(id).ok().and_then(|n| n["Description"]["Hostname"].as_str().map(String::from)).unwrap_or_else(|| id.to_string())
}

fn ports_str(svc: &Value) -> String {
    svc["Endpoint"]["Ports"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|p| format!("{}:{}->{}/{}", if p["PublishMode"] == "host" { "" } else { "*" }, p["PublishedPort"].as_u64().unwrap_or(0), p["TargetPort"].as_u64().unwrap_or(0), p["Protocol"].as_str().unwrap_or("tcp")))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn image_str(img: &str) -> String {
    img.split('@').next().unwrap_or(img).to_string()
}

fn task_rows(tasks: Vec<Value>, no_trunc: bool) -> Vec<Value> {
    let svcs: HashMap<String, String> = swarm::services(&HashMap::new(), false).unwrap_or_default().iter().map(|s| (s["ID"].as_str().unwrap_or_default().to_string(), s["Spec"]["Name"].as_str().unwrap_or_default().to_string())).collect();
    let mut groups: BTreeMap<(String, String), Vec<Value>> = BTreeMap::new();
    for t in tasks {
        let svc = svcs.get(t["ServiceID"].as_str().unwrap_or_default()).cloned().unwrap_or_default();
        let slot = match t["Slot"].as_u64() {
            Some(s) if s > 0 => format!("{:09}", s),
            _ if t.get("JobIteration").is_some() => "000000000".to_string(),
            _ => t["NodeID"].as_str().unwrap_or_default().to_string(),
        };
        groups.entry((svc, slot)).or_default().push(t);
    }
    let mut rows = Vec::new();
    for ((svc, _), mut list) in groups {
        list.sort_by(|a, b| b["CreatedAt"].as_str().cmp(&a["CreatedAt"].as_str()));
        for (i, t) in list.iter().enumerate() {
            let name = match t["Slot"].as_u64() {
                Some(s) if s > 0 => format!("{}.{}", svc, s),
                _ if t.get("JobIteration").is_some() => format!("{}.0", svc),
                _ => format!("{}.{}", svc, t["NodeID"].as_str().unwrap_or_default()),
            };
            let id = t["ID"].as_str().unwrap_or_default();
            let ts = t["Status"]["Timestamp"].as_str().and_then(util::parse_rfc3339).unwrap_or(0);
            let err = t["Status"]["Err"].as_str().unwrap_or_default();
            let err = if err.is_empty() { String::new() } else if no_trunc || err.len() <= 30 { format!("\"{}\"", err) } else { format!("\"{}…\"", &err[..29]) };
            rows.push(json!({
                "ID": if no_trunc { id.to_string() } else { short(id) },
                "Name": if i == 0 { name } else { format!(" \\_ {}", name) },
                "Image": image_str(t["Spec"]["ContainerSpec"]["Image"].as_str().unwrap_or_default()),
                "Node": node_name(t["NodeID"].as_str().unwrap_or_default()),
                "DesiredState": capitalize(t["DesiredState"].as_str().unwrap_or_default()),
                "CurrentState": format!("{} {}", capitalize(t["Status"]["State"].as_str().unwrap_or_default()), util::ago(ts).to_lowercase()),
                "Error": err,
                "Ports": "",
            }));
        }
    }
    rows
}

const TASK_HEADERS: &[(&str, &str)] = &[("ID", "ID"), ("Name", "NAME"), ("Image", "IMAGE"), ("Node", "NODE"), ("DesiredState", "DESIRED STATE"), ("CurrentState", "CURRENT STATE"), ("Error", "ERROR"), ("Ports", "PORTS")];
const TASK_FORMAT: &str = "table {{.ID}}\t{{.Name}}\t{{.Image}}\t{{.Node}}\t{{.DesiredState}}\t{{.CurrentState}}\t{{.Error}}\t{{.Ports}}";

pub fn task_list(filter: &[String]) -> Result<Vec<Value>> {
    swarm::tasks(&parse_filters(filter))
}

pub fn print_task_list(tasks: Vec<Value>, quiet: bool, no_trunc: bool, fmt: Option<String>) -> Result<i32> {
    print_tasks(tasks, quiet, no_trunc, fmt)
}

fn print_tasks(tasks: Vec<Value>, quiet: bool, no_trunc: bool, fmt: Option<String>) -> Result<i32> {
    let rows = task_rows(tasks, no_trunc);
    if quiet {
        for r in rows {
            println!("{}", r["ID"].as_str().unwrap_or_default());
        }
        return Ok(0);
    }
    print!("{}", format::list_output(fmt.as_deref().unwrap_or(TASK_FORMAT), &rows, TASK_HEADERS, fmt.is_none().then_some("No matching tasks."))?);
    Ok(0)
}

fn report(r: Result<()>, ok: &str) -> i32 {
    match r {
        Ok(()) => {
            println!("{}", ok);
            0
        }
        Err(e) => {
            eprintln!("Error response from daemon: {}", crate::runtime::error_message(&e));
            1
        }
    }
}

pub fn cmd_swarm(c: SwarmCmd) -> Result<i32> {
    match c {
        SwarmCmd::Init { advertise_addr, listen_addr, availability, default_addr_pool, task_history_limit, force_new_cluster, autolock, cert_expiry } => {
            let mut req = json!({"AdvertiseAddr": advertise_addr.unwrap_or_default(), "ListenAddr": listen_addr.unwrap_or_else(|| "0.0.0.0:2377".into()), "Availability": availability.unwrap_or_default(), "ForceNewCluster": force_new_cluster, "AutoLockManagers": autolock});
            if let Some(e) = dur(&cert_expiry)? {
                req["Spec"]["CAConfig"] = json!({"NodeCertExpiry": e});
            }
            if !default_addr_pool.is_empty() {
                req["DefaultAddrPool"] = json!(default_addr_pool);
            }
            if let Some(l) = task_history_limit {
                req["Spec"]["Orchestration"] = json!({"TaskHistoryRetentionLimit": l});
            }
            let node = swarm::init(&req)?;
            let s = swarm::inspect()?;
            let addr = swarm::info_json()?["NodeAddr"].as_str().unwrap_or_default().to_string();
            println!("Swarm initialized: current node ({}) is now a manager.\n\nTo add a worker to this swarm, run the following command:\n\n    docker swarm join --token {} {}:2377\n\nTo add a manager to this swarm, run 'docker swarm join-token manager' and follow the instructions.\n", node, s["JoinTokens"]["Worker"].as_str().unwrap_or_default(), addr);
            if autolock {
                print_unlock_command(swarm::unlock_key()?["UnlockKey"].as_str().unwrap_or_default());
            }
            Ok(0)
        }
        SwarmCmd::Join { token, advertise_addr, listen_addr, availability, addr } => {
            let req = json!({
                "RemoteAddrs": [addr.unwrap_or_default()],
                "JoinToken": token.unwrap_or_default(),
                "AdvertiseAddr": advertise_addr.unwrap_or_default(),
                "ListenAddr": listen_addr.unwrap_or_else(|| "0.0.0.0:2377".into()),
                "Availability": availability.unwrap_or_default(),
            });
            let role = swarm::join(&req)?;
            println!("This node joined a swarm as a {}.", role);
            Ok(0)
        }
        SwarmCmd::JoinToken { quiet, rotate, role } => {
            let key = match role.as_str() {
                "worker" => "Worker",
                "manager" => "Manager",
                other => bail!("unknown role {}", other),
            };
            if rotate {
                let s = swarm::inspect()?;
                swarm::update(s["Version"]["Index"].as_u64(), &s["Spec"], key == "Worker", key == "Manager", false)?;
                if !quiet {
                    println!("Successfully rotated {} join token.\n", role);
                }
            }
            let s = swarm::inspect()?;
            let token = s["JoinTokens"][key].as_str().unwrap_or_default();
            if quiet {
                println!("{}", token);
            } else {
                let addr = swarm::info_json()?["NodeAddr"].as_str().unwrap_or_default().to_string();
                println!("To add a {} to this swarm, run the following command:\n\n    docker swarm join --token {} {}:2377\n", role, token, addr);
            }
            Ok(0)
        }
        SwarmCmd::Leave { force } => {
            swarm::leave(force)?;
            println!("Node left the swarm.");
            Ok(0)
        }
        SwarmCmd::Update { task_history_limit, autolock, cert_expiry, dispatcher_heartbeat, max_snapshots, snapshot_interval } => {
            let s = swarm::inspect()?;
            let mut spec = s["Spec"].clone();
            if let Some(l) = task_history_limit {
                spec["Orchestration"]["TaskHistoryRetentionLimit"] = json!(l);
            }
            if let Some(a) = autolock {
                spec["EncryptionConfig"]["AutoLockManagers"] = json!(a);
            }
            if let Some(e) = dur(&cert_expiry)? {
                spec["CAConfig"]["NodeCertExpiry"] = json!(e);
            }
            if let Some(h) = dur(&dispatcher_heartbeat)? {
                spec["Dispatcher"]["HeartbeatPeriod"] = json!(h);
            }
            if let Some(m) = max_snapshots {
                spec["Raft"]["KeepOldSnapshots"] = json!(m);
            }
            if let Some(i) = snapshot_interval {
                spec["Raft"]["SnapshotInterval"] = json!(i);
            }
            swarm::update(s["Version"]["Index"].as_u64(), &spec, false, false, false)?;
            println!("Swarm updated.");
            if autolock == Some(true) {
                print_unlock_command(swarm::unlock_key()?["UnlockKey"].as_str().unwrap_or_default());
            }
            Ok(0)
        }
        SwarmCmd::UnlockKey { quiet, rotate } => {
            if rotate {
                let s = swarm::inspect()?;
                if !s["Spec"]["EncryptionConfig"]["AutoLockManagers"].as_bool().unwrap_or(false) {
                    return Err(crate::cli::client_err("cannot rotate because autolock is not turned on"));
                }
                swarm::update(s["Version"]["Index"].as_u64(), &s["Spec"], false, false, true)?;
                if !quiet {
                    println!("Successfully rotated manager unlock key.\n");
                }
            }
            let key = swarm::unlock_key().map_err(|e| crate::cli::client_err(format!("could not fetch unlock key: Error response from daemon: {}", crate::runtime::error_message(&e))))?["UnlockKey"].as_str().unwrap_or_default().to_string();
            if key.is_empty() {
                return Err(crate::cli::client_err("no unlock key is set"));
            }
            if quiet {
                println!("{}", key);
            } else {
                print_unlock_command(&key);
            }
            Ok(0)
        }
        SwarmCmd::Unlock => {
            match swarm::info_json()?["LocalNodeState"].as_str() {
                Some("locked") => {}
                Some("inactive") | None => return Err(crate::cli::client_err("Error: This node is not part of a swarm")),
                _ => return Err(crate::cli::client_err("Error: swarm is not locked")),
            }
            let mut key = String::new();
            if unsafe { libc::isatty(0) } == 1 {
                print!("Please enter unlock key: ");
                std::io::Write::flush(&mut std::io::stdout())?;
                std::io::stdin().read_line(&mut key)?;
            } else {
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut key)?;
            }
            swarm::unlock(key.trim())?;
            Ok(0)
        }
        SwarmCmd::Ca { rotate, quiet, detach, cert_expiry, ca_cert, ca_key, external_ca } => {
            if !rotate {
                for (flag, set) in [("ca-cert", ca_cert.is_some()), ("ca-key", ca_key.is_some()), ("cert-expiry", cert_expiry.is_some()), ("external-ca", external_ca.is_some())] {
                    if set {
                        return Err(crate::cli::client_err(format!("`--{}` flag requires the `--rotate` flag to update the CA", flag)));
                    }
                }
                return print_trust_root();
            }
            let s = swarm::inspect()?;
            let mut spec = s["Spec"].clone();
            let read = |p: &str| std::fs::read_to_string(p).map_err(|e| crate::cli::client_err(format!("unable to read {}: {}", p, e)));
            match (&ca_cert, &ca_key) {
                (Some(c), Some(k)) => {
                    spec["CAConfig"]["SigningCACert"] = json!(read(c)?);
                    spec["CAConfig"]["SigningCAKey"] = json!(read(k)?);
                }
                (None, Some(_)) => return Err(crate::cli::client_err("--ca-key is only allowed with --ca-cert")),
                (Some(c), None) => spec["CAConfig"]["SigningCACert"] = json!(read(c)?),
                (None, None) => {
                    if let Some(o) = spec["CAConfig"].as_object_mut() {
                        o.remove("SigningCACert");
                        o.remove("SigningCAKey");
                    }
                    spec["CAConfig"]["ForceRotate"] = json!(spec["CAConfig"]["ForceRotate"].as_u64().unwrap_or(0) + 1);
                }
            }
            if let Some(ext) = &external_ca {
                let mut e = json!({"Protocol": "cfssl"});
                for kv in ext.split(',') {
                    match kv.split_once('=') {
                        Some(("protocol", v)) => e["Protocol"] = json!(v),
                        Some(("url", v)) => e["URL"] = json!(v),
                        Some(("cacert", v)) => e["CACert"] = json!(read(v)?),
                        Some((k, v)) => {
                            e["Options"][k] = json!(v);
                        }
                        None => return Err(crate::cli::client_err(format!("invalid field '{}' must be a key=value pair", kv))),
                    }
                }
                spec["CAConfig"]["ExternalCAs"] = json!([e]);
            }
            if let Some(e) = dur(&cert_expiry)? {
                spec["CAConfig"]["NodeCertExpiry"] = json!(e);
            }
            swarm::update(s["Version"]["Index"].as_u64(), &spec, false, false, false)?;
            if detach {
                return Ok(0);
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            let (done, total) = loop {
                let root = swarm::inspect()?["TLSInfo"]["TrustRoot"].as_str().unwrap_or_default().to_string();
                let nodes = swarm::nodes(&Default::default())?;
                let ready: Vec<&Value> = nodes.iter().filter(|n| n["Status"]["State"] == "ready").collect();
                let done = ready.iter().filter(|n| n["Description"]["TLSInfo"]["TrustRoot"] == root.as_str()).count();
                if done == ready.len() || std::time::Instant::now() > deadline {
                    break (done, ready.len());
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            };
            if !quiet {
                let bar = "=".repeat(50);
                println!("rotated TLS certificates: [{}>] {}/{} nodes", bar, done, total);
                println!("rotated CA certificates: [{}>] {}/{} nodes", bar, done, total);
            }
            print_trust_root()
        }
    }
}

fn print_unlock_command(key: &str) {
    if !key.is_empty() {
        println!("To unlock a swarm manager after it restarts, run the `docker swarm unlock`\ncommand and provide the following key:\n\n    {}\n\nRemember to store this key in a password manager, since without it you\nwill not be able to restart the manager.", key);
    }
}

fn print_trust_root() -> Result<i32> {
    let root = swarm::inspect()?["TLSInfo"]["TrustRoot"].as_str().unwrap_or_default().to_string();
    if root.is_empty() {
        return Err(crate::cli::client_err("No CA information available"));
    }
    println!("{}", root.trim());
    Ok(0)
}

pub fn cmd_node(c: NodeCmd) -> Result<i32> {
    match c {
        NodeCmd::Ls { quiet, format: fmt, filter } => {
            let me = swarm::info_json()?["NodeID"].as_str().unwrap_or_default().to_string();
            let rows: Vec<Value> = swarm::nodes(&parse_filters(&filter))?
                .iter()
                .map(|n| {
                    json!({
                        "ID": format!("{}{}", n["ID"].as_str().unwrap_or_default(), if n["ID"] == me.as_str() { " *" } else { "" }),
                        "Hostname": n["Description"]["Hostname"],
                        "Status": capitalize(n["Status"]["State"].as_str().unwrap_or_default()),
                        "Availability": capitalize(n["Spec"]["Availability"].as_str().unwrap_or_default()),
                        "ManagerStatus": if n["ManagerStatus"].is_null() { String::new() } else if n["ManagerStatus"]["Leader"].as_bool().unwrap_or(false) { "Leader".to_string() } else { capitalize(n["ManagerStatus"]["Reachability"].as_str().unwrap_or_default()) },
                        "EngineVersion": n["Description"]["Engine"]["EngineVersion"],
                        "Self": n["ID"] == me.as_str(),
                    })
                })
                .collect();
            if quiet {
                for n in swarm::nodes(&parse_filters(&filter))? {
                    println!("{}", n["ID"].as_str().unwrap_or_default());
                }
                return Ok(0);
            }
            let f = fmt.as_deref().unwrap_or("table {{.ID}}\t{{.Hostname}}\t{{.Status}}\t{{.Availability}}\t{{.ManagerStatus}}\t{{.EngineVersion}}");
            print!("{}", format::list_output(f, &rows, &[("ID", "ID"), ("Hostname", "HOSTNAME"), ("Status", "STATUS"), ("Availability", "AVAILABILITY"), ("ManagerStatus", "MANAGER STATUS"), ("EngineVersion", "ENGINE VERSION")], fmt.is_none().then_some("No matching nodes."))?);
            Ok(0)
        }
        NodeCmd::Inspect { format: fmt, pretty, nodes } => {
            let items: Vec<Value> = nodes.iter().map(|n| swarm::node(n)).collect::<Result<_>>()?;
            if pretty {
                for n in &items {
                    println!("ID:\t\t\t{}\nHostname:\t\t{}\nStatus:\n State:\t\t\t{}\n Availability:\t\t{}\n Address:\t\t{}\nManager Status:\n Address:\t\t{}\n Raft Status:\t\tReachable\n Leader:\t\tYes\nPlatform:\n Operating System:\t{}\n Architecture:\t\t{}\nEngine Version:\t\t{}", n["ID"].as_str().unwrap_or_default(), n["Description"]["Hostname"].as_str().unwrap_or_default(), capitalize(n["Status"]["State"].as_str().unwrap_or_default()), capitalize(n["Spec"]["Availability"].as_str().unwrap_or_default()), n["Status"]["Addr"].as_str().unwrap_or_default(), n["ManagerStatus"]["Addr"].as_str().unwrap_or_default(), n["Description"]["Platform"]["OS"].as_str().unwrap_or_default(), n["Description"]["Platform"]["Architecture"].as_str().unwrap_or_default(), n["Description"]["Engine"]["EngineVersion"].as_str().unwrap_or_default());
                }
                return Ok(0);
            }
            crate::cli::print_inspect(&items, fmt.as_deref())?;
            Ok(0)
        }
        NodeCmd::Update { availability, label_add, label_rm, role, node } => {
            let n = swarm::node(&node)?;
            let mut spec = n["Spec"].clone();
            if let Some(a) = availability {
                spec["Availability"] = json!(a);
            }
            if let Some(r) = role {
                spec["Role"] = json!(r);
            }
            let mut labels = spec["Labels"].clone();
            if !labels.is_object() {
                labels = json!({});
            }
            for l in label_rm {
                labels.as_object_mut().unwrap().remove(&l);
            }
            for (k, v) in kv_map(&label_add) {
                labels[k] = json!(v);
            }
            spec["Labels"] = labels;
            swarm::node_update(&node, n["Version"]["Index"].as_u64(), &spec)?;
            println!("{}", node);
            Ok(0)
        }
        NodeCmd::Promote { nodes } => {
            let mut code = 0;
            for n in nodes {
                let node = swarm::node(&n)?;
                if node["Spec"]["Role"] == "manager" {
                    println!("Node {} is already a manager.", n);
                    continue;
                }
                let mut spec = node["Spec"].clone();
                spec["Role"] = json!("manager");
                code |= report(swarm::node_update(&n, node["Version"]["Index"].as_u64(), &spec), &format!("Node {} promoted to a manager in the swarm.", n));
            }
            Ok(code)
        }
        NodeCmd::Demote { nodes } => {
            let mut code = 0;
            for n in nodes {
                let node = swarm::node(&n)?;
                let mut spec = node["Spec"].clone();
                spec["Role"] = json!("worker");
                code |= report(swarm::node_update(&n, node["Version"]["Index"].as_u64(), &spec), &format!("Manager {} demoted in the swarm.", n));
            }
            Ok(code)
        }
        NodeCmd::Rm { force, nodes } => {
            let mut code = 0;
            for n in nodes {
                code |= report(swarm::node_remove(&n, force), &n);
            }
            Ok(code)
        }
        NodeCmd::Ps { quiet, no_trunc, filter, format: fmt, nodes } => {
            let mut f = parse_filters(&filter);
            f.insert("node".into(), if nodes.is_empty() { vec!["self".into()] } else { nodes });
            print_tasks(swarm::tasks(&f)?, quiet, no_trunc, fmt)
        }
    }
}

pub fn cmd_service(c: ServiceCmd) -> Result<i32> {
    match c {
        ServiceCmd::Create { opts, image, args } => {
            let mut spec = json!({"TaskTemplate": {"ContainerSpec": {"Image": image}}});
            if !args.is_empty() {
                spec["TaskTemplate"]["ContainerSpec"]["Args"] = json!(args);
            }
            apply_opts(&mut spec, &opts, true)?;
            let resp = swarm::service_create(&spec)?;
            let id = resp["ID"].as_str().unwrap_or_default().to_string();
            println!("{}", id);
            if !opts.detach {
                converge(&id, opts.quiet)?;
            }
            Ok(0)
        }
        ServiceCmd::Ls { quiet, format: fmt, filter } => {
            let svcs = swarm::services(&parse_filters(&filter), true)?;
            if quiet {
                for s in &svcs {
                    println!("{}", short(s["ID"].as_str().unwrap_or_default()));
                }
                return Ok(0);
            }
            let rows: Vec<Value> = svcs
                .iter()
                .map(|s| {
                    let st = &s["ServiceStatus"];
                    let mode = s["Spec"]["Mode"].as_object().and_then(|m| m.keys().next().cloned()).unwrap_or_default();
                    let mode = match mode.as_str() {
                        "Replicated" => "replicated",
                        "Global" => "global",
                        "ReplicatedJob" => "replicated job",
                        _ => "global job",
                    };
                    let replicas = if mode.ends_with("job") {
                        format!("{}/{} ({}/{} completed)", st["RunningTasks"], st["DesiredTasks"], st["CompletedTasks"], s["Spec"]["Mode"]["ReplicatedJob"]["TotalCompletions"].as_u64().unwrap_or(1))
                    } else {
                        format!("{}/{}", st["RunningTasks"], st["DesiredTasks"])
                    };
                    json!({"ID": short(s["ID"].as_str().unwrap_or_default()), "Name": s["Spec"]["Name"], "Mode": mode, "Replicas": replicas, "Image": image_str(s["Spec"]["TaskTemplate"]["ContainerSpec"]["Image"].as_str().unwrap_or_default()), "Ports": ports_str(s)})
                })
                .collect();
            let f = fmt.as_deref().unwrap_or("table {{.ID}}\t{{.Name}}\t{{.Mode}}\t{{.Replicas}}\t{{.Image}}\t{{.Ports}}");
            print!("{}", format::list_output(f, &rows, &[("ID", "ID"), ("Name", "NAME"), ("Mode", "MODE"), ("Replicas", "REPLICAS"), ("Image", "IMAGE"), ("Ports", "PORTS")], fmt.is_none().then_some("No matching services."))?);
            Ok(0)
        }
        ServiceCmd::Ps { quiet, no_trunc, filter, format: fmt, services } => {
            let mut all = Vec::new();
            for s in &services {
                let svc = swarm::service(s)?;
                let mut f = parse_filters(&filter);
                f.insert("service".into(), vec![svc["ID"].as_str().unwrap_or_default().to_string()]);
                all.extend(swarm::tasks(&f)?);
            }
            print_tasks(all, quiet, no_trunc, fmt)
        }
        ServiceCmd::Inspect { format: fmt, pretty, services } => {
            let items: Vec<Value> = services.iter().map(|s| swarm::service(s)).collect::<Result<_>>()?;
            if pretty {
                for s in &items {
                    let cs = &s["Spec"]["TaskTemplate"]["ContainerSpec"];
                    let mode = s["Spec"]["Mode"].as_object().and_then(|m| m.keys().next().cloned()).unwrap_or_default();
                    println!("\nID:\t\t{}\nName:\t\t{}\nService Mode:\t{}", s["ID"].as_str().unwrap_or_default(), s["Spec"]["Name"].as_str().unwrap_or_default(), mode);
                    if let Some(r) = s["Spec"]["Mode"]["Replicated"]["Replicas"].as_u64() {
                        println!(" Replicas:\t{}", r);
                    }
                    println!("ContainerSpec:\n Image:\t\t{}", cs["Image"].as_str().unwrap_or_default());
                    if let Some(a) = cs["Args"].as_array() {
                        println!(" Args:\t\t{}", a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" "));
                    }
                    if let Some(e) = cs["Env"].as_array() {
                        println!(" Env:\t\t{}", e.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" "));
                    }
                    let ports = ports_str(s);
                    if !ports.is_empty() {
                        println!("Ports:\n {}", ports);
                    }
                }
                return Ok(0);
            }
            crate::cli::print_inspect(&items, fmt.as_deref())?;
            Ok(0)
        }
        ServiceCmd::Logs { follow, tail, timestamps, no_task_ids, raw, service } => {
            let is_task = swarm::service(&service).is_err();
            let svc_name = if is_task {
                let t = swarm::task(&service)?;
                swarm::service(t["ServiceID"].as_str().unwrap_or_default())?["Spec"]["Name"].as_str().unwrap_or_default().to_string()
            } else {
                swarm::service(&service)?["Spec"]["Name"].as_str().unwrap_or_default().to_string()
            };
            let opts = swarm::LogOpts { follow, tail: tail.filter(|t| t != "all").and_then(|t| t.parse().ok()), since: None, timestamps, stdout: true, stderr: true, details: true };
            let mut w = LogPrinter { svc: svc_name, raw, no_task_ids, timestamps, buf: Vec::new() };
            swarm::logs(&service, is_task, &opts, &mut w)?;
            Ok(0)
        }
        ServiceCmd::Rm { services } => {
            let mut code = 0;
            for s in services {
                code |= report(swarm::service_remove(&s), &s);
            }
            Ok(code)
        }
        ServiceCmd::Scale { detach, pairs } => {
            let mut code = 0;
            for p in pairs {
                let (name, n) = p.split_once('=').ok_or_else(|| anyhow!("invalid scale specifier '{}'.\nSee 'docker service scale --help'.", p))?;
                let n: u64 = n.parse().map_err(|_| anyhow!("invalid replicas value {}: invalid syntax", n))?;
                let svc = swarm::service(name)?;
                let mut spec = svc["Spec"].clone();
                if spec["Mode"].get("Replicated").is_none() {
                    eprintln!("{}: scale can only be used with replicated or replicated-job mode", name);
                    code = 1;
                    continue;
                }
                spec["Mode"]["Replicated"]["Replicas"] = json!(n);
                swarm::service_update(name, svc["Version"]["Index"].as_u64(), &spec, false)?;
                println!("{} scaled to {}", name, n);
                if !detach {
                    converge(svc["ID"].as_str().unwrap_or_default(), false)?;
                }
            }
            Ok(code)
        }
        ServiceCmd::Update { opts, upd, service } => {
            let svc = swarm::service(&service)?;
            let id = svc["ID"].as_str().unwrap_or_default().to_string();
            if upd.rollback {
                swarm::service_update(&service, svc["Version"]["Index"].as_u64(), &Value::Null, true)?;
            } else {
                let mut spec = svc["Spec"].clone();
                apply_opts(&mut spec, &opts, false)?;
                apply_update(&mut spec, &upd)?;
                swarm::service_update(&service, svc["Version"]["Index"].as_u64(), &spec, false)?;
            }
            println!("{}", service);
            if !opts.detach {
                converge(&id, opts.quiet)?;
            }
            Ok(0)
        }
        ServiceCmd::Rollback { detach, quiet, service } => {
            let svc = swarm::service(&service)?;
            swarm::service_update(&service, svc["Version"]["Index"].as_u64(), &Value::Null, true)?;
            println!("{}", service);
            if !detach {
                converge(svc["ID"].as_str().unwrap_or_default(), quiet)?;
            }
            Ok(0)
        }
    }
}

struct LogPrinter {
    svc: String,
    raw: bool,
    no_task_ids: bool,
    timestamps: bool,
    buf: Vec<u8>,
}

impl std::io::Write for LogPrinter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        while self.buf.len() >= 8 {
            let n = u32::from_be_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]) as usize;
            if self.buf.len() < 8 + n {
                break;
            }
            let stream = self.buf[0];
            let payload: Vec<u8> = self.buf[8..8 + n].to_vec();
            self.buf.drain(..8 + n);
            let line = String::from_utf8_lossy(&payload).to_string();
            let (ts, rest) = if self.timestamps { line.split_once(' ').map(|(a, b)| (format!("{} ", a), b.to_string())).unwrap_or_default() } else { (String::new(), line) };
            let (details, msg) = rest.split_once(' ').unwrap_or((&rest, ""));
            let d: HashMap<&str, &str> = details.split(',').filter_map(|kv| kv.split_once('=')).collect();
            let task = d.get("com.docker.swarm.task.id").copied().unwrap_or_default();
            let node = node_name(d.get("com.docker.swarm.node.id").copied().unwrap_or_default());
            let slot = swarm::task(task).ok().map(|t| t["Slot"].as_u64().map(|s| s.to_string()).unwrap_or_else(|| t["NodeID"].as_str().unwrap_or_default().to_string())).unwrap_or_default();
            let prefix = if self.raw {
                String::new()
            } else if self.no_task_ids {
                format!("{}.{}@{}    | ", self.svc, slot, node)
            } else {
                format!("{}.{}.{}@{}    | ", self.svc, slot, short(task), node)
            };
            let out = format!("{}{}{}", ts, prefix, msg);
            if stream == 2 {
                eprint!("{}", out);
            } else {
                print!("{}", out);
            }
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stdout().flush()
    }
}


pub fn cmd_secret(kind: &str, c: SecretCmd) -> Result<i32> {
    let label = &kind[..kind.len() - 1];
    match c {
        SecretCmd::Create { label: labels, name, file } => {
            let file = file.ok_or_else(|| anyhow!("\"docker {} create\" requires exactly 2 arguments.", label))?;
            let mut data = Vec::new();
            if file == "-" {
                std::io::stdin().read_to_end(&mut data)?;
            } else {
                data = std::fs::read(&file).map_err(|e| anyhow!("error reading content from {:?}: {}", file, e))?;
            }
            let spec = json!({"Name": name, "Labels": kv_map(&labels), "Data": base64::engine::general_purpose::STANDARD.encode(&data)});
            let r = swarm::secret_create(kind, &spec)?;
            println!("{}", r["ID"].as_str().unwrap_or_default());
            Ok(0)
        }
        SecretCmd::Ls { quiet, format: fmt, filter } => {
            let items = swarm::secrets(kind, &parse_filters(&filter))?;
            if quiet {
                for s in &items {
                    println!("{}", s["ID"].as_str().unwrap_or_default());
                }
                return Ok(0);
            }
            let rows: Vec<Value> = items
                .iter()
                .map(|s| {
                    let created = s["CreatedAt"].as_str().and_then(util::parse_rfc3339).unwrap_or(0);
                    let updated = s["UpdatedAt"].as_str().and_then(util::parse_rfc3339).unwrap_or(0);
                    json!({"ID": s["ID"], "Name": s["Spec"]["Name"], "Driver": s["Spec"]["Driver"]["Name"].as_str().unwrap_or(""), "CreatedAt": util::ago(created), "UpdatedAt": util::ago(updated)})
                })
                .collect();
            let default = if kind == "secrets" { "table {{.ID}}\t{{.Name}}\t{{.Driver}}\t{{.CreatedAt}}\t{{.UpdatedAt}}" } else { "table {{.ID}}\t{{.Name}}\t{{.CreatedAt}}\t{{.UpdatedAt}}" };
            let f = fmt.as_deref().unwrap_or(default);
            print!("{}", format::list_output(f, &rows, &[("ID", "ID"), ("Name", "NAME"), ("Driver", "DRIVER"), ("CreatedAt", "CREATED"), ("UpdatedAt", "UPDATED")], fmt.is_none().then_some("No matching objects."))?);
            Ok(0)
        }
        SecretCmd::Inspect { format: fmt, pretty, names } => {
            let items: Vec<Value> = names.iter().map(|n| swarm::secret(kind, n)).collect::<Result<_>>()?;
            if pretty {
                for s in &items {
                    println!("ID:              {}\nName:              {}\nCreated at:        {}\nUpdated at:        {}", s["ID"].as_str().unwrap_or_default(), s["Spec"]["Name"].as_str().unwrap_or_default(), s["CreatedAt"].as_str().unwrap_or_default(), s["UpdatedAt"].as_str().unwrap_or_default());
                    if kind == "configs" {
                        let data = base64::engine::general_purpose::STANDARD.decode(s["Spec"]["Data"].as_str().unwrap_or_default()).unwrap_or_default();
                        println!("Data:\n{}", String::from_utf8_lossy(&data));
                    }
                }
                return Ok(0);
            }
            crate::cli::print_inspect(&items, fmt.as_deref())?;
            Ok(0)
        }
        SecretCmd::Rm { names } => {
            let mut code = 0;
            for n in names {
                code |= report(swarm::secret_remove(kind, &n), &n);
            }
            Ok(code)
        }
    }
}
