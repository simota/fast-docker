//! The typed compose model of compose-go v2.4.7 (types/*.go): how its
//! mapstructure decoding converts each field and how encoding/json and
//! yaml.v3 print the resulting structs (field order, omitempty, custom
//! marshalers), plus the Go formatting those marshalers rely on.

use crate::compose_yaml::{yaml_key_less, Out};
use anyhow::{anyhow, bail, Result};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fmt {
    Json,
    Yaml,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Omit {
    Empty,
    YamlOnly,
    Never,
}

#[derive(Clone, Copy)]
enum T {
    Str,
    Bool,
    Int,
    F32,
    Dur,
    Bytes,
    Cpus,
    Count,
    Cmd,
    List,
    Map,
    MapEq,
    Hosts,
    HcTest,
    Ulimit,
    EnvFile,
    Ssh,
    PtrBool,
    PtrInt,
    PtrDur,
    Rec(&'static [F]),
    PtrRec(&'static [F]),
    Slice(&'static T),
    Dict(&'static T),
    Ext,
}

struct F {
    y: &'static str,
    j: &'static str,
    t: T,
    o: Omit,
}

const fn f(name: &'static str, t: T) -> F {
    F { y: name, j: name, t, o: Omit::Empty }
}

const fn keep(name: &'static str, t: T) -> F {
    F { y: name, j: name, t, o: Omit::Never }
}

const fn json_keep(name: &'static str, t: T) -> F {
    F { y: name, j: name, t, o: Omit::YamlOnly }
}

const fn bare(y: &'static str, j: &'static str, t: T) -> F {
    F { y, j, t, o: Omit::Never }
}

const EXT: F = f("#extensions", T::Ext);

const HOOK: &[F] = &[json_keep("command", T::Cmd), f("user", T::Str), f("privileged", T::Bool), f("working_dir", T::Str), f("environment", T::MapEq), EXT];
const TRIGGER: &[F] = &[keep("path", T::Str), keep("action", T::Str), f("target", T::Str), f("exec", T::Rec(HOOK)), f("ignore", T::List), f("include", T::List), f("initial_sync", T::Bool), EXT];
const DEVELOP: &[F] = &[f("watch", T::Slice(&T::Rec(TRIGGER))), EXT];
const FILEREF: &[F] = &[f("source", T::Str), f("target", T::Str), f("uid", T::Str), f("gid", T::Str), f("mode", T::PtrInt), EXT];
const BUILD: &[F] = &[
    f("context", T::Str),
    f("dockerfile", T::Str),
    f("dockerfile_inline", T::Str),
    f("entitlements", T::List),
    f("args", T::MapEq),
    f("ssh", T::Ssh),
    f("labels", T::Map),
    f("cache_from", T::List),
    f("cache_to", T::List),
    f("no_cache", T::Bool),
    f("additional_contexts", T::Map),
    f("pull", T::Bool),
    f("extra_hosts", T::Hosts),
    f("isolation", T::Str),
    f("network", T::Str),
    f("target", T::Str),
    f("secrets", T::Slice(&T::Rec(FILEREF))),
    f("shm_size", T::Bytes),
    f("tags", T::List),
    f("ulimits", T::Dict(&T::Ulimit)),
    f("platforms", T::List),
    f("privileged", T::Bool),
    EXT,
];
const WEIGHT_DEVICE: &[F] = &[bare("path", "Path", T::Str), bare("weight", "Weight", T::Int), EXT];
const THROTTLE_DEVICE: &[F] = &[bare("path", "Path", T::Str), bare("rate", "Rate", T::Bytes), EXT];
const BLKIO: &[F] = &[
    f("weight", T::Int),
    f("weight_device", T::Slice(&T::Rec(WEIGHT_DEVICE))),
    f("device_read_bps", T::Slice(&T::Rec(THROTTLE_DEVICE))),
    f("device_read_iops", T::Slice(&T::Rec(THROTTLE_DEVICE))),
    f("device_write_bps", T::Slice(&T::Rec(THROTTLE_DEVICE))),
    f("device_write_iops", T::Slice(&T::Rec(THROTTLE_DEVICE))),
    EXT,
];
const CREDSPEC: &[F] = &[f("config", T::Str), f("file", T::Str), f("registry", T::Str), EXT];
const DEPENDENCY: &[F] = &[f("condition", T::Str), f("restart", T::Bool), EXT, keep("required", T::Bool)];
const DEVICE_REQUEST: &[F] = &[f("capabilities", T::List), f("driver", T::Str), f("count", T::Count), f("device_ids", T::List), f("options", T::Map)];
const DISCRETE: &[F] = &[keep("kind", T::Str), keep("value", T::Int), EXT];
const GENERIC: &[F] = &[f("discrete_resource_spec", T::PtrRec(DISCRETE)), EXT];
const RESOURCE: &[F] = &[f("cpus", T::Cpus), f("memory", T::Bytes), f("pids", T::Int), f("devices", T::Slice(&T::Rec(DEVICE_REQUEST))), f("generic_resources", T::Slice(&T::Rec(GENERIC))), EXT];
const RESOURCES: &[F] = &[f("limits", T::PtrRec(RESOURCE)), f("reservations", T::PtrRec(RESOURCE)), EXT];
const UPDATE: &[F] = &[f("parallelism", T::PtrInt), f("delay", T::Dur), f("failure_action", T::Str), f("monitor", T::Dur), f("max_failure_ratio", T::F32), f("order", T::Str), EXT];
const RESTART_POLICY: &[F] = &[f("condition", T::Str), f("delay", T::PtrDur), f("max_attempts", T::PtrInt), f("window", T::PtrDur), EXT];
const PREFERENCE: &[F] = &[f("spread", T::Str), EXT];
const PLACEMENT: &[F] = &[f("constraints", T::List), f("preferences", T::Slice(&T::Rec(PREFERENCE))), f("max_replicas_per_node", T::Int), EXT];
const DEPLOY: &[F] = &[
    f("mode", T::Str),
    f("replicas", T::PtrInt),
    f("labels", T::Map),
    f("update_config", T::PtrRec(UPDATE)),
    f("rollback_config", T::PtrRec(UPDATE)),
    f("resources", T::Rec(RESOURCES)),
    f("restart_policy", T::PtrRec(RESTART_POLICY)),
    f("placement", T::Rec(PLACEMENT)),
    f("endpoint_mode", T::Str),
    EXT,
];
const DEVICE_MAPPING: &[F] = &[f("source", T::Str), f("target", T::Str), f("permissions", T::Str), EXT];
const EXTENDS: &[F] = &[f("file", T::Str), f("service", T::Str)];
const HEALTHCHECK: &[F] = &[f("test", T::HcTest), f("timeout", T::PtrDur), f("interval", T::PtrDur), f("retries", T::PtrInt), f("start_period", T::PtrDur), f("start_interval", T::PtrDur), f("disable", T::Bool), EXT];
const LOGGING: &[F] = &[f("driver", T::Str), f("options", T::Map), EXT];
const SERVICE_NETWORK: &[F] = &[f("priority", T::Int), f("aliases", T::List), f("ipv4_address", T::Str), f("ipv6_address", T::Str), f("link_local_ips", T::List), f("mac_address", T::Str), f("driver_opts", T::Map), EXT];
const PORT: &[F] = &[f("name", T::Str), f("mode", T::Str), f("host_ip", T::Str), f("target", T::Int), f("published", T::Str), f("protocol", T::Str), f("app_protocol", T::Str), EXT];
const VOLUME_BIND: &[F] = &[f("selinux", T::Str), f("propagation", T::Str), f("create_host_path", T::Bool), f("recursive", T::Str), EXT];
const VOLUME_VOLUME: &[F] = &[f("nocopy", T::Bool), f("subpath", T::Str), EXT];
const VOLUME_TMPFS: &[F] = &[f("size", T::Bytes), f("mode", T::Int), EXT];
const SERVICE_VOLUME: &[F] = &[
    f("type", T::Str),
    f("source", T::Str),
    f("target", T::Str),
    f("read_only", T::Bool),
    f("consistency", T::Str),
    f("bind", T::PtrRec(VOLUME_BIND)),
    f("volume", T::PtrRec(VOLUME_VOLUME)),
    f("tmpfs", T::PtrRec(VOLUME_TMPFS)),
    EXT,
];
const SERVICE: &[F] = &[
    f("profiles", T::List),
    f("annotations", T::Map),
    f("attach", T::PtrBool),
    f("build", T::PtrRec(BUILD)),
    f("develop", T::PtrRec(DEVELOP)),
    f("blkio_config", T::PtrRec(BLKIO)),
    f("cap_add", T::List),
    f("cap_drop", T::List),
    f("cgroup_parent", T::Str),
    f("cgroup", T::Str),
    f("cpu_count", T::Int),
    f("cpu_percent", T::F32),
    f("cpu_period", T::Int),
    f("cpu_quota", T::Int),
    f("cpu_rt_period", T::Int),
    f("cpu_rt_runtime", T::Int),
    f("cpus", T::F32),
    f("cpuset", T::Str),
    f("cpu_shares", T::Int),
    json_keep("command", T::Cmd),
    f("configs", T::Slice(&T::Rec(FILEREF))),
    f("container_name", T::Str),
    f("credential_spec", T::PtrRec(CREDSPEC)),
    f("depends_on", T::Dict(&T::Rec(DEPENDENCY))),
    f("deploy", T::PtrRec(DEPLOY)),
    f("device_cgroup_rules", T::List),
    f("devices", T::Slice(&T::Rec(DEVICE_MAPPING))),
    f("dns", T::List),
    f("dns_opt", T::List),
    f("dns_search", T::List),
    f("dockerfile", T::Str),
    f("domainname", T::Str),
    json_keep("entrypoint", T::Cmd),
    f("environment", T::MapEq),
    f("env_file", T::Slice(&T::EnvFile)),
    f("expose", T::List),
    f("extends", T::PtrRec(EXTENDS)),
    f("external_links", T::List),
    f("extra_hosts", T::Hosts),
    f("group_add", T::List),
    f("gpus", T::Slice(&T::Rec(DEVICE_REQUEST))),
    f("hostname", T::Str),
    f("healthcheck", T::PtrRec(HEALTHCHECK)),
    f("image", T::Str),
    f("init", T::PtrBool),
    f("ipc", T::Str),
    f("isolation", T::Str),
    f("labels", T::Map),
    f("label_file", T::List),
    f("links", T::List),
    f("logging", T::PtrRec(LOGGING)),
    f("log_driver", T::Str),
    f("log_opt", T::Map),
    f("mem_limit", T::Bytes),
    f("mem_reservation", T::Bytes),
    f("memswap_limit", T::Bytes),
    f("mem_swappiness", T::Bytes),
    f("mac_address", T::Str),
    f("net", T::Str),
    f("network_mode", T::Str),
    f("networks", T::Dict(&T::PtrRec(SERVICE_NETWORK))),
    f("oom_kill_disable", T::Bool),
    f("oom_score_adj", T::Int),
    f("pid", T::Str),
    f("pids_limit", T::Int),
    f("platform", T::Str),
    f("ports", T::Slice(&T::Rec(PORT))),
    f("privileged", T::Bool),
    f("pull_policy", T::Str),
    f("read_only", T::Bool),
    f("restart", T::Str),
    f("runtime", T::Str),
    f("scale", T::PtrInt),
    f("secrets", T::Slice(&T::Rec(FILEREF))),
    f("security_opt", T::List),
    f("shm_size", T::Bytes),
    f("stdin_open", T::Bool),
    f("stop_grace_period", T::PtrDur),
    f("stop_signal", T::Str),
    f("storage_opt", T::Map),
    f("sysctls", T::Map),
    f("tmpfs", T::List),
    f("tty", T::Bool),
    f("ulimits", T::Dict(&T::Ulimit)),
    f("user", T::Str),
    f("userns_mode", T::Str),
    f("uts", T::Str),
    f("volume_driver", T::Str),
    f("volumes", T::Slice(&T::Rec(SERVICE_VOLUME))),
    f("volumes_from", T::List),
    f("working_dir", T::Str),
    f("post_start", T::Slice(&T::Rec(HOOK))),
    f("pre_stop", T::Slice(&T::Rec(HOOK))),
    EXT,
];
const IPAM_POOL: &[F] = &[f("subnet", T::Str), f("gateway", T::Str), f("ip_range", T::Str), f("aux_addresses", T::Map), EXT];
const IPAM: &[F] = &[f("driver", T::Str), f("config", T::Slice(&T::PtrRec(IPAM_POOL))), EXT];
const NETWORK: &[F] = &[
    f("name", T::Str),
    f("driver", T::Str),
    f("driver_opts", T::Map),
    f("ipam", T::Rec(IPAM)),
    f("external", T::Bool),
    f("internal", T::Bool),
    f("attachable", T::Bool),
    f("labels", T::Map),
    f("enable_ipv6", T::PtrBool),
    EXT,
];
const VOLUME: &[F] = &[f("name", T::Str), f("driver", T::Str), f("driver_opts", T::Map), f("external", T::Bool), f("labels", T::Map), EXT];
const FILE_OBJECT: &[F] = &[
    f("name", T::Str),
    f("file", T::Str),
    f("environment", T::Str),
    f("content", T::Str),
    f("external", T::Bool),
    f("labels", T::Map),
    f("driver", T::Str),
    f("driver_opts", T::Map),
    f("template_driver", T::Str),
    EXT,
];

#[derive(Clone, Debug)]
enum G {
    Nil,
    Bool(bool),
    Int(i64),
    F32(f32),
    Str(String),
    Dur(i64),
    Bytes(i64),
    List(Vec<G>),
    Dict(BTreeMap<String, G>),
    Rec(Vec<G>),
    Ptr(Box<G>),
    Raw(Value),
    Opt(Option<String>),
    Ulimit(i64, i64, i64),
    EnvFile(String, bool, String),
}

fn type_err(path: &str, want: &str, v: &Value) -> anyhow::Error {
    anyhow!("'{}' expected type '{}', got unconvertible type '{}', value: '{}'", path, want, go_type_name(v), go_sprint(v))
}

fn int_of(v: &Value, path: &str) -> Result<i64> {
    match v {
        Value::Null => Ok(0),
        Value::Number(n) => Ok(n.as_i64().or_else(|| n.as_u64().map(|u| u as i64)).unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64)),
        Value::String(s) => s.parse::<i64>().map_err(|_| anyhow!("{}: strconv.ParseInt: parsing {}: invalid syntax", path, go_quote(s))),
        other => Err(type_err(path, "int", other)),
    }
}

fn str_list(v: &Value) -> Vec<G> {
    match v {
        Value::Array(a) => a.iter().map(|x| G::Str(go_sprint(x))).collect(),
        other => vec![G::Str(go_sprint(other))],
    }
}

fn decode(t: &T, v: &Value, path: &str) -> Result<G> {
    Ok(match t {
        T::Str => match v {
            Value::Null => G::Str(String::new()),
            other => G::Str(go_sprint(other)),
        },
        T::Bool | T::PtrBool => {
            let b = match v {
                Value::Null if matches!(t, T::PtrBool) => return Ok(G::Nil),
                Value::Null => false,
                Value::Bool(b) => *b,
                Value::String(s) => to_boolean(s).map_err(|e| anyhow!("{}: {}", path, e))?,
                other => return Err(type_err(path, "bool", other)),
            };
            if matches!(t, T::PtrBool) {
                G::Ptr(Box::new(G::Bool(b)))
            } else {
                G::Bool(b)
            }
        }
        T::Int | T::Count | T::PtrInt => {
            if v.is_null() && matches!(t, T::PtrInt) {
                return Ok(G::Nil);
            }
            let i = match (t, v) {
                (T::Count, Value::String(s)) if s.eq_ignore_ascii_case("all") => -1,
                (T::Count, Value::String(s)) => s.parse::<i64>().map_err(|_| anyhow!("invalid value {}, the only value allowed is 'all' or a number", go_quote(s)))?,
                _ => int_of(v, path)?,
            };
            if matches!(t, T::PtrInt) {
                G::Ptr(Box::new(G::Int(i)))
            } else {
                G::Int(i)
            }
        }
        T::F32 | T::Cpus => G::F32(match v {
            Value::Null => 0.0,
            Value::Number(n) => n.as_f64().unwrap_or(0.0) as f32,
            Value::String(s) => s.parse::<f64>().map_err(|_| anyhow!("{}: strconv.ParseFloat: parsing {}: invalid syntax", path, go_quote(s)))? as f32,
            other => return Err(type_err(path, "float32", other)),
        }),
        T::Dur | T::PtrDur => {
            if v.is_null() {
                return Ok(if matches!(t, T::PtrDur) { G::Nil } else { G::Dur(0) });
            }
            let d = G::Dur(parse_go_duration(&go_sprint(v)).map_err(|e| anyhow!("{}: {}", path, e))?);
            if matches!(t, T::PtrDur) {
                G::Ptr(Box::new(d))
            } else {
                d
            }
        }
        T::Bytes => G::Bytes(match v {
            Value::Number(n) if n.is_i64() || n.is_u64() => n.as_i64().unwrap_or(i64::MAX),
            Value::String(s) => ram_in_bytes(s).map_err(|e| anyhow!("{}: {}", path, e))?,
            _ => 0,
        }),
        T::Cmd => match v {
            Value::Null => G::Nil,
            Value::String(s) => G::List(shellwords(s)?.into_iter().map(G::Str).collect()),
            other => G::List(str_list(other)),
        },
        T::List => match v {
            Value::Null => G::Nil,
            other => G::List(str_list(other)),
        },
        T::HcTest => match v {
            Value::Null => G::Nil,
            Value::String(s) => G::List(vec![G::Str("CMD-SHELL".into()), G::Str(s.clone())]),
            other => G::List(str_list(other)),
        },
        T::Map => match v {
            Value::Null => G::Nil,
            Value::Object(m) => G::Dict(m.iter().map(|(k, x)| (k.clone(), G::Str(if x.is_null() { String::new() } else { go_sprint(x) }))).collect()),
            Value::Array(a) => G::Dict(
                a.iter()
                    .map(|x| {
                        let s = go_sprint(x);
                        match s.split_once('=') {
                            Some((k, v)) => (k.to_string(), G::Str(v.to_string())),
                            None => (s, G::Str(String::new())),
                        }
                    })
                    .collect(),
            ),
            other => return Err(type_err(path, "map[string]string", other)),
        },
        T::MapEq => match v {
            Value::Null => G::Nil,
            Value::Object(m) => G::Dict(m.iter().map(|(k, x)| (k.clone(), G::Opt(if x.is_null() { None } else { Some(go_sprint(x)) }))).collect()),
            Value::Array(a) => G::Dict(
                a.iter()
                    .map(|x| {
                        let s = go_sprint(x);
                        match s.split_once('=') {
                            Some((k, v)) => (k.to_string(), G::Opt(Some(v.to_string()))),
                            None => (s, G::Opt(None)),
                        }
                    })
                    .collect(),
            ),
            other => return Err(type_err(path, "map[string]*string", other)),
        },
        T::Hosts => match v {
            Value::Null => G::Nil,
            other => G::Dict(hosts_list(other)?.into_iter().map(|(k, ips)| (k, G::List(ips.into_iter().map(G::Str).collect()))).collect()),
        },
        T::Ulimit => match v {
            Value::Number(_) => G::Ulimit(int_of(v, path)?, 0, 0),
            Value::Object(m) => G::Ulimit(0, int_of(m.get("soft").unwrap_or(&Value::Null), path)?, int_of(m.get("hard").unwrap_or(&Value::Null), path)?),
            Value::Null => G::Nil,
            other => bail!("unexpected value type {} for ulimit", go_type_name(other)),
        },
        T::EnvFile => match v {
            Value::String(s) => G::EnvFile(s.clone(), true, String::new()),
            Value::Object(m) => G::EnvFile(
                m.get("path").map(go_sprint).unwrap_or_default(),
                m.get("required").and_then(Value::as_bool).unwrap_or(false),
                m.get("format").map(go_sprint).unwrap_or_default(),
            ),
            _ => G::Nil,
        },
        T::Ssh => match v {
            Value::Object(m) => G::List(m.iter().map(|(id, p)| G::Str(if p.is_null() { id.clone() } else { format!("{}: {}", id, go_sprint(p)) })).collect()),
            Value::Null => G::Nil,
            other => bail!("invalid ssh config type {}", go_type_name(other)),
        },
        T::Ext => match v {
            Value::Object(m) if !m.is_empty() => G::Raw(v.clone()),
            _ => G::Nil,
        },
        T::Rec(fields) => decode_rec(fields, v, path)?,
        T::PtrRec(fields) => match v {
            Value::Null => G::Nil,
            other => G::Ptr(Box::new(decode_rec(fields, other, path)?)),
        },
        T::Slice(inner) => match v {
            Value::Null => G::Nil,
            Value::Array(a) => G::List(a.iter().enumerate().map(|(i, x)| decode(inner, x, &format!("{}[{}]", path, i))).collect::<Result<_>>()?),
            other => return Err(type_err(path, "slice", other)),
        },
        T::Dict(inner) => match v {
            Value::Null => G::Nil,
            Value::Object(m) => G::Dict(m.iter().map(|(k, x)| Ok((k.clone(), decode(inner, x, &format!("{}[{}]", path, k))?))).collect::<Result<_>>()?),
            other => return Err(type_err(path, "map", other)),
        },
    })
}

fn decode_rec(fields: &[F], v: &Value, path: &str) -> Result<G> {
    let empty = Map::new();
    let m = match v {
        Value::Object(m) => m,
        Value::Null => &empty,
        other => return Err(type_err(path, "struct", other)),
    };
    let mut out = Vec::with_capacity(fields.len());
    for fd in fields {
        let x = m.get(fd.y).unwrap_or(&Value::Null);
        out.push(decode(&fd.t, x, &format!("{}.{}", path, fd.y))?);
    }
    Ok(G::Rec(out))
}

fn is_zero(t: &T, g: &G, fmt: Fmt) -> bool {
    match g {
        G::Nil => true,
        G::Bool(b) => !b,
        G::Int(i) | G::Dur(i) | G::Bytes(i) => *i == 0,
        G::F32(x) => *x == 0.0,
        G::Str(s) => s.is_empty(),
        G::List(l) => l.is_empty() && !(matches!(t, T::Cmd) && fmt == Fmt::Yaml),
        G::Dict(d) => d.is_empty(),
        G::Rec(vals) => {
            fmt == Fmt::Yaml
                && match t {
                    T::Rec(fields) | T::PtrRec(fields) => fields.iter().zip(vals).all(|(fd, x)| is_zero(&fd.t, x, fmt)),
                    _ => false,
                }
        }
        G::Ptr(_) | G::Ulimit(..) | G::EnvFile(..) | G::Opt(_) => false,
        G::Raw(v) => v.is_null() || v.as_object().is_some_and(|m| m.is_empty()),
    }
}

fn sorted_entries(mut e: Vec<(String, Out)>, fmt: Fmt) -> Out {
    match fmt {
        Fmt::Json => e.sort_by(|a, b| a.0.cmp(&b.0)),
        Fmt::Yaml => e.sort_by(|a, b| yaml_key_less(&a.0, &b.0)),
    }
    Out::Map(e)
}

fn encode(t: &T, g: &G, fmt: Fmt) -> Out {
    match (t, g) {
        (_, G::Nil) => Out::Null,
        (_, G::Bool(b)) => Out::Bool(*b),
        (_, G::Int(i)) => Out::Int(*i),
        (_, G::F32(x)) => Out::F32(*x),
        (_, G::Str(s)) => Out::Str(s.clone()),
        (_, G::Dur(d)) => Out::Str(go_duration(*d)),
        (_, G::Bytes(b)) => Out::Str(b.to_string()),
        (T::PtrBool, G::Ptr(x)) => encode(&T::Bool, x, fmt),
        (T::PtrInt, G::Ptr(x)) => encode(&T::Int, x, fmt),
        (T::PtrDur, G::Ptr(x)) => encode(&T::Dur, x, fmt),
        (T::PtrRec(fields), G::Ptr(x)) => encode(&T::Rec(fields), x, fmt),
        (T::Rec(fields), G::Rec(vals)) => encode_rec(fields, vals, fmt),
        (T::Slice(inner), G::List(items)) => Out::Seq(items.iter().map(|x| encode(inner, x, fmt)).collect()),
        (_, G::List(items)) => Out::Seq(items.iter().map(|x| encode(&T::Str, x, fmt)).collect()),
        (T::Hosts, G::Dict(d)) => {
            let mut l: Vec<String> = d.iter().flat_map(|(k, ips)| match ips {
                G::List(ips) => ips.iter().map(|ip| format!("{}={}", k, scalar_str(ip))).collect::<Vec<_>>(),
                _ => Vec::new(),
            }).collect();
            l.sort();
            Out::Seq(l.into_iter().map(Out::Str).collect())
        }
        (T::Dict(inner), G::Dict(d)) => sorted_entries(d.iter().map(|(k, x)| (k.clone(), encode(inner, x, fmt))).collect(), fmt),
        (_, G::Dict(d)) => sorted_entries(d.iter().map(|(k, x)| (k.clone(), match x {
            G::Opt(None) => Out::Null,
            G::Opt(Some(s)) => Out::Str(s.clone()),
            other => encode(&T::Str, other, fmt),
        })).collect(), fmt),
        (_, G::Ulimit(single, soft, hard)) => {
            if *single != 0 {
                Out::Int(*single)
            } else if fmt == Fmt::Yaml {
                Out::Map(vec![("soft".into(), Out::Int(*soft)), ("hard".into(), Out::Int(*hard))])
            } else {
                let mut e = Vec::new();
                if *soft != 0 {
                    e.push(("soft".into(), Out::Int(*soft)));
                }
                if *hard != 0 {
                    e.push(("hard".into(), Out::Int(*hard)));
                }
                Out::Map(e)
            }
        }
        (_, G::EnvFile(path, required, format)) => {
            if *required {
                Out::Str(path.clone())
            } else if fmt == Fmt::Yaml {
                Out::Map(vec![("path".into(), Out::Str(path.clone())), ("required".into(), Out::Bool(false))])
            } else {
                let mut e = Vec::new();
                if !path.is_empty() {
                    e.push(("path".into(), Out::Str(path.clone())));
                }
                e.push(("required".into(), Out::Bool(false)));
                if !format.is_empty() {
                    e.push(("format".into(), Out::Str(format.clone())));
                }
                Out::Map(e)
            }
        }
        (_, G::Raw(v)) => raw_out(v, fmt),
        (_, G::Opt(o)) => o.clone().map(Out::Str).unwrap_or(Out::Null),
        (_, G::Ptr(x)) => encode(&T::Str, x, fmt),
        (_, G::Rec(_)) => Out::Null,
    }
}

fn scalar_str(g: &G) -> String {
    match g {
        G::Str(s) => s.clone(),
        _ => String::new(),
    }
}

fn encode_rec(fields: &[F], vals: &[G], fmt: Fmt) -> Out {
    let mut e = Vec::new();
    let mut ext: Vec<(String, Out)> = Vec::new();
    for (fd, g) in fields.iter().zip(vals) {
        if matches!(fd.t, T::Ext) {
            if let (Fmt::Yaml, G::Raw(Value::Object(m))) = (fmt, g) {
                ext = m.iter().map(|(k, v)| (k.clone(), raw_out(v, fmt))).collect();
                ext.sort_by(|a, b| yaml_key_less(&a.0, &b.0));
            }
            continue;
        }
        let omit = match fd.o {
            Omit::Empty => is_zero(&fd.t, g, fmt),
            Omit::YamlOnly => fmt == Fmt::Yaml && is_zero(&fd.t, g, fmt),
            Omit::Never => false,
        };
        if !omit {
            e.push((if fmt == Fmt::Json { fd.j } else { fd.y }.to_string(), encode(&fd.t, g, fmt)));
        }
    }
    e.extend(ext);
    Out::Map(e)
}

pub fn raw_out(v: &Value, fmt: Fmt) -> Out {
    match v {
        Value::Null => Out::Null,
        Value::Bool(b) => Out::Bool(*b),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => Out::Int(i),
            (None, Some(u)) => Out::Uint(u),
            _ => Out::F64(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => Out::Str(s.clone()),
        Value::Array(a) => Out::Seq(a.iter().map(|x| raw_out(x, fmt)).collect()),
        Value::Object(m) => sorted_entries(m.iter().map(|(k, x)| (k.clone(), raw_out(x, fmt))).collect(), fmt),
    }
}

pub fn mapping_with_equals(v: &Value) -> BTreeMap<String, Option<String>> {
    match decode(&T::MapEq, v, "") {
        Ok(G::Dict(d)) => d.into_iter().map(|(k, g)| (k, if let G::Opt(o) = g { o } else { None })).collect(),
        _ => BTreeMap::new(),
    }
}

pub fn mapping(v: &Value) -> BTreeMap<String, String> {
    match decode(&T::Map, v, "") {
        Ok(G::Dict(d)) => d.into_iter().map(|(k, g)| (k, scalar_str(&g))).collect(),
        _ => BTreeMap::new(),
    }
}

pub fn healthcheck_test(v: &Value) -> Vec<String> {
    match decode(&T::HcTest, v, "") {
        Ok(G::List(l)) => l.iter().map(scalar_str).collect(),
        _ => Vec::new(),
    }
}

pub fn float32(v: &Value) -> f32 {
    match decode(&T::F32, v, "") {
        Ok(G::F32(x)) => x,
        _ => 0.0,
    }
}

pub fn unit_bytes(v: &Value) -> i64 {
    match decode(&T::Bytes, v, "") {
        Ok(G::Bytes(b)) => b,
        _ => 0,
    }
}

/// A resource map of the project, typed as compose-go types it.
#[derive(Clone, Copy)]
pub enum Kind {
    Service,
    Network,
    Volume,
    Secret,
    Config,
}

fn kind_fields(k: Kind) -> &'static [F] {
    match k {
        Kind::Service => SERVICE,
        Kind::Network => NETWORK,
        Kind::Volume => VOLUME,
        Kind::Secret | Kind::Config => FILE_OBJECT,
    }
}

/// `dict[key]` (a map of `kind`) printed as compose-go prints it.
pub fn encode_resources(dict: &Value, kind: Kind, fmt: Fmt) -> Result<Out> {
    let mut e = Vec::new();
    for (name, v) in dict.as_object().into_iter().flatten() {
        let mut v = v.clone();
        if let Value::Object(m) = &mut v {
            match kind {
                Kind::Secret => {
                    m.remove("content");
                    if let Some(Value::Object(ext)) = m.get_mut("#extensions") {
                        ext.remove("x-#value");
                    }
                }
                Kind::Config if m.get("environment").is_some_and(|e| !go_sprint(e).is_empty()) => {
                    m.remove("content");
                }
                _ => {}
            }
        }
        let g = decode_rec(kind_fields(kind), &v, name)?;
        e.push((name.clone(), encode(&T::Rec(kind_fields(kind)), &g, fmt)));
    }
    Ok(sorted_entries(e, fmt))
}

/// The whole project (`dict` holds the services to print) as
/// `Project.MarshalJSON` / `Project.MarshalYAML` build it.
pub fn encode_project(dict: &Value, fmt: Fmt) -> Result<Out> {
    let mut e: Vec<(String, Out)> = Vec::new();
    let name = dict["name"].as_str().unwrap_or_default().to_string();
    if fmt == Fmt::Json || !name.is_empty() {
        e.push(("name".into(), Out::Str(name)));
    }
    e.push(("services".into(), encode_resources(&dict["services"], Kind::Service, fmt)?));
    for (key, kind) in [("networks", Kind::Network), ("volumes", Kind::Volume), ("secrets", Kind::Secret), ("configs", Kind::Config)] {
        if dict[key].as_object().is_some_and(|m| !m.is_empty()) {
            e.push((key.into(), encode_resources(&dict[key], kind, fmt)?));
        }
    }
    let mut ext: Vec<(String, Out)> = dict["#extensions"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), raw_out(v, fmt))).collect();
    match fmt {
        Fmt::Json => {
            e.extend(ext);
            Ok(sorted_entries(e, fmt))
        }
        Fmt::Yaml => {
            ext.sort_by(|a, b| yaml_key_less(&a.0, &b.0));
            e.extend(ext);
            Ok(Out::Map(e))
        }
    }
}

pub fn out_to_value(o: &Out) -> Value {
    match o {
        Out::Null => Value::Null,
        Out::Bool(b) => Value::Bool(*b),
        Out::Int(i) => Value::from(*i),
        Out::Uint(u) => Value::from(*u),
        Out::F32(x) => go_json_float(*x as f64, true).parse::<f64>().ok().and_then(serde_json::Number::from_f64).map(Value::Number).unwrap_or(Value::Null),
        Out::F64(x) => serde_json::Number::from_f64(*x).map(Value::Number).unwrap_or(Value::Null),
        Out::Str(s) => Value::String(s.clone()),
        Out::Seq(a) => Value::Array(a.iter().map(out_to_value).collect()),
        Out::Map(e) => Value::Object(e.iter().map(|(k, v)| (k.clone(), out_to_value(v))).collect()),
    }
}

/// `json.MarshalIndent(v, "", "  ")`.
pub fn to_go_json(o: &Out) -> String {
    let mut s = String::new();
    write_json(o, &mut s, 0);
    s
}

fn write_json(o: &Out, s: &mut String, depth: usize) {
    match o {
        Out::Null => s.push_str("null"),
        Out::Bool(b) => s.push_str(if *b { "true" } else { "false" }),
        Out::Int(i) => s.push_str(&i.to_string()),
        Out::Uint(u) => s.push_str(&u.to_string()),
        Out::F32(x) => s.push_str(&go_json_float(*x as f64, true)),
        Out::F64(x) => s.push_str(&go_json_float(*x, false)),
        Out::Str(x) => go_json_string(x, s),
        Out::Seq(a) if a.is_empty() => s.push_str("[]"),
        Out::Map(e) if e.is_empty() => s.push_str("{}"),
        Out::Seq(a) => {
            s.push('[');
            for (i, x) in a.iter().enumerate() {
                s.push_str(if i == 0 { "\n" } else { ",\n" });
                s.push_str(&"  ".repeat(depth + 1));
                write_json(x, s, depth + 1);
            }
            s.push('\n');
            s.push_str(&"  ".repeat(depth));
            s.push(']');
        }
        Out::Map(e) => {
            s.push('{');
            for (i, (k, x)) in e.iter().enumerate() {
                s.push_str(if i == 0 { "\n" } else { ",\n" });
                s.push_str(&"  ".repeat(depth + 1));
                go_json_string(k, s);
                s.push_str(": ");
                write_json(x, s, depth + 1);
            }
            s.push('\n');
            s.push_str(&"  ".repeat(depth));
            s.push('}');
        }
    }
}

fn go_json_string(x: &str, s: &mut String) {
    s.push('"');
    for c in x.chars() {
        match c {
            '"' => s.push_str("\\\""),
            '\\' => s.push_str("\\\\"),
            '\n' => s.push_str("\\n"),
            '\r' => s.push_str("\\r"),
            '\t' => s.push_str("\\t"),
            '\x08' => s.push_str("\\b"),
            '\x0c' => s.push_str("\\f"),
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => s.push_str(&format!("\\u{:04x}", c as u32)),
            c if (c as u32) < 0x20 => s.push_str(&format!("\\u{:04x}", c as u32)),
            c => s.push(c),
        }
    }
    s.push('"');
}

/// Shortest decimal digits and exponent of `x` (`d.ddd` × 10^exp).
fn shortest(x: f64, single: bool) -> (bool, String, i32) {
    let e = if single { format!("{:e}", x as f32) } else { format!("{:e}", x) };
    let neg = e.starts_with('-');
    let e = e.trim_start_matches('-');
    let (mant, exp) = e.split_once('e').unwrap_or((e, "0"));
    (neg, mant.replace('.', ""), exp.parse().unwrap_or(0))
}

fn fixed(digits: &str, exp: i32) -> String {
    let dp = exp + 1;
    let n = digits.len() as i32;
    if dp <= 0 {
        format!("0.{}{}", "0".repeat((-dp) as usize), digits)
    } else if dp >= n {
        format!("{}{}", digits, "0".repeat((dp - n) as usize))
    } else {
        format!("{}.{}", &digits[..dp as usize], &digits[dp as usize..])
    }
}

fn exponent(digits: &str, exp: i32) -> String {
    let mant = if digits.len() > 1 { format!("{}.{}", &digits[..1], &digits[1..]) } else { digits.to_string() };
    format!("{}e{}{:02}", mant, if exp < 0 { '-' } else { '+' }, exp.abs())
}

/// `strconv.FormatFloat(x, 'g', -1, 32|64)` (also `fmt.Sprint`).
pub fn go_format_g(x: f64, single: bool) -> String {
    if x == 0.0 {
        return "0".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "+Inf".into() } else { "-Inf".into() };
    }
    if x.is_nan() {
        return "NaN".into();
    }
    let (neg, digits, exp) = shortest(x, single);
    let body = if exp < -4 || exp >= 6 { exponent(&digits, exp) } else { fixed(&digits, exp) };
    if neg {
        format!("-{}", body)
    } else {
        body
    }
}

/// encoding/json's float formatting.
pub fn go_json_float(x: f64, single: bool) -> String {
    if x == 0.0 {
        return "0".into();
    }
    let abs = x.abs();
    let (neg, digits, exp) = shortest(x, single);
    let small_or_huge = if single { (abs as f32) < 1e-6 || (abs as f32) >= 1e21 } else { abs < 1e-6 || abs >= 1e21 };
    let mut body = if small_or_huge { exponent(&digits, exp) } else { fixed(&digits, exp) };
    if small_or_huge {
        if let Some(i) = body.find("e-0") {
            body.remove(i + 2);
        }
    }
    if neg {
        format!("-{}", body)
    } else {
        body
    }
}

pub fn go_quote(s: &str) -> String {
    format!("{:?}", s)
}

/// `fmt.Sprint` of a decoded YAML value.
pub fn go_sprint(v: &Value) -> String {
    match v {
        Value::Null => "<nil>".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => i.to_string(),
            (None, Some(u)) => u.to_string(),
            _ => go_format_g(n.as_f64().unwrap_or(0.0), false),
        },
        Value::String(s) => s.clone(),
        Value::Array(a) => format!("[{}]", a.iter().map(go_sprint).collect::<Vec<_>>().join(" ")),
        Value::Object(m) => format!("map[{}]", m.iter().map(|(k, x)| format!("{}:{}", k, go_sprint(x))).collect::<Vec<_>>().join(" ")),
    }
}

/// Go's `%T` of a decoded YAML value.
pub fn go_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "<nil>",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float64",
        Value::Number(n) if n.is_u64() && n.as_i64().is_none() => "uint64",
        Value::Number(_) => "int",
        Value::String(_) => "string",
        Value::Array(_) => "[]interface {}",
        Value::Object(_) => "map[string]interface {}",
    }
}

/// compose-go's `toBoolean` cast.
pub fn to_boolean(s: &str) -> Result<bool> {
    match s.to_lowercase().as_str() {
        "true" | "y" | "yes" | "on" => Ok(true),
        "false" | "n" | "no" | "off" => Ok(false),
        _ => bail!("invalid boolean: {}", s),
    }
}

/// `time.Duration.String()`.
pub fn go_duration(d: i64) -> String {
    if d == 0 {
        return "0s".into();
    }
    let neg = d < 0;
    let mut u = d.unsigned_abs();
    let frac = |u: u64, prec: u32| -> (String, u64) {
        let p = 10u64.pow(prec);
        let f = u % p;
        if f == 0 {
            return (String::new(), u / p);
        }
        let s = format!("{:0width$}", f, width = prec as usize);
        (format!(".{}", s.trim_end_matches('0')), u / p)
    };
    let body = if u < 1_000_000_000 {
        let (prec, unit) = if u < 1_000 {
            (0, "ns")
        } else if u < 1_000_000 {
            (3, "µs")
        } else {
            (6, "ms")
        };
        let (fr, whole) = frac(u, prec);
        format!("{}{}{}", whole, fr, unit)
    } else {
        let (fr, secs) = frac(u, 9);
        u = secs;
        let mut s = format!("{}{}s", u % 60, fr);
        u /= 60;
        if u > 0 {
            s = format!("{}m{}", u % 60, s);
            u /= 60;
            if u > 0 {
                s = format!("{}h{}", u, s);
            }
        }
        s
    };
    if neg {
        format!("-{}", body)
    } else {
        body
    }
}

/// `time.ParseDuration`.
pub fn parse_go_duration(orig: &str) -> Result<i64> {
    let invalid = || anyhow!("time: invalid duration {}", go_quote(orig));
    let mut s = orig;
    let mut neg = false;
    if let Some(rest) = s.strip_prefix('-') {
        neg = true;
        s = rest;
    } else if let Some(rest) = s.strip_prefix('+') {
        s = rest;
    }
    if s == "0" {
        return Ok(0);
    }
    if s.is_empty() {
        return Err(invalid());
    }
    let mut total: u128 = 0;
    while !s.is_empty() {
        if !(s.starts_with('.') || s.as_bytes()[0].is_ascii_digit()) {
            return Err(invalid());
        }
        let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        let whole = &s[..end];
        s = &s[end..];
        let mut fraction = "";
        if let Some(rest) = s.strip_prefix('.') {
            let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
            fraction = &rest[..end];
            s = &rest[end..];
        }
        if whole.is_empty() && fraction.is_empty() {
            return Err(invalid());
        }
        let end = s.find(|c: char| c == '.' || c.is_ascii_digit()).unwrap_or(s.len());
        let unit = &s[..end];
        s = &s[end..];
        if unit.is_empty() {
            bail!("time: missing unit in duration {}", go_quote(orig));
        }
        let mul: u128 = match unit {
            "ns" => 1,
            "us" | "µs" | "μs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60_000_000_000,
            "h" => 3_600_000_000_000,
            _ => bail!("time: unknown unit {} in duration {}", go_quote(unit), go_quote(orig)),
        };
        let w: u128 = if whole.is_empty() { 0 } else { whole.parse().map_err(|_| invalid())? };
        total += w * mul;
        if !fraction.is_empty() {
            let digits = &fraction[..fraction.len().min(30)];
            let f: u128 = digits.parse().map_err(|_| invalid())?;
            total += f * mul / 10u128.pow(digits.len() as u32);
        }
        if total > i64::MAX as u128 + u128::from(neg) {
            return Err(invalid());
        }
    }
    Ok(if neg { (total as i128).wrapping_neg() as i64 } else { total as i64 })
}

/// go-units `RAMInBytes`.
pub fn ram_in_bytes(size: &str) -> Result<i64> {
    let invalid = || anyhow!("invalid size: '{}'", size);
    let sep = size.bytes().rposition(|b| b"01234567890. ".contains(&b)).ok_or_else(invalid)?;
    let (num, sfx) = if size.as_bytes()[sep] != b' ' { (&size[..=sep], &size[sep + 1..]) } else { (&size[..sep], &size[sep + 1..]) };
    let n: f64 = num.trim().parse().map_err(|_| anyhow!("strconv.ParseFloat: parsing {}: invalid syntax", go_quote(num)))?;
    if n < 0.0 {
        return Err(invalid());
    }
    if sfx.is_empty() {
        return Ok(n as i64);
    }
    let bad = || anyhow!("invalid suffix: '{}'", sfx);
    if sfx.len() > 3 {
        return Err(bad());
    }
    let low = sfx.to_lowercase();
    let b = low.as_bytes();
    if b[0] == b'b' {
        return if b.len() > 1 { Err(bad()) } else { Ok(n as i64) };
    }
    let mul: f64 = match b[0] {
        b'k' => 1024.0,
        b'm' => 1024f64.powi(2),
        b'g' => 1024f64.powi(3),
        b't' => 1024f64.powi(4),
        b'p' => 1024f64.powi(5),
        _ => return Err(bad()),
    };
    if (b.len() == 2 && b[1] != b'b') || (b.len() == 3 && &low[1..] != "ib") {
        return Err(bad());
    }
    Ok((n * mul) as i64)
}

/// mattn/go-shellwords `Parse` with its defaults (no env, no backticks).
pub fn shellwords(line: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut buf = String::new();
    let (mut escaped, mut dq, mut sq, mut bq, mut dollar) = (false, false, false, false, false);
    let mut got = false;
    for r in line.chars() {
        if escaped {
            buf.push(r);
            escaped = false;
            got = true;
            continue;
        }
        if r == '\\' {
            if sq {
                buf.push(r);
            } else {
                escaped = true;
            }
            continue;
        }
        if matches!(r, ' ' | '\t' | '\r' | '\n') {
            if sq || dq || bq || dollar {
                buf.push(r);
            } else if got {
                args.push(std::mem::take(&mut buf));
                got = false;
            }
            continue;
        }
        match r {
            '`' if !sq && !dq && !dollar => bq = !bq,
            ')' if !sq && !dq && !bq => dollar = !dollar,
            '(' if !sq && !dq && !bq => {
                if !dollar && buf.ends_with('$') {
                    dollar = true;
                    buf.push('(');
                    continue;
                }
                bail!("invalid command line string");
            }
            '"' if !sq && !dollar => {
                if dq {
                    got = true;
                }
                dq = !dq;
                continue;
            }
            '\'' if !dq && !dollar => {
                if sq {
                    got = true;
                }
                sq = !sq;
                continue;
            }
            ';' | '&' | '|' | '<' | '>' if !(sq || dq || bq || dollar) => {
                if r == '>' && buf.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                    got = false;
                }
                break;
            }
            _ => {}
        }
        got = true;
        buf.push(r);
    }
    if got {
        args.push(buf);
    }
    if escaped || sq || dq || bq || dollar {
        bail!("invalid command line string");
    }
    Ok(args)
}

/// compose-go `HostsList` decoding: host name to addresses.
pub fn hosts_list(v: &Value) -> Result<BTreeMap<String, Vec<String>>> {
    let mut list: BTreeMap<String, Vec<String>> = BTreeMap::new();
    match v {
        Value::Object(m) => {
            for (host, e) in m {
                let ips = match e {
                    Value::Null => vec![String::new()],
                    Value::String(s) => vec![s.clone()],
                    Value::Array(a) => a.iter().map(go_sprint).collect(),
                    other => bail!("unexpected value type {} for extra_hosts entry", go_type_name(other)),
                };
                list.insert(host.clone(), ips);
            }
        }
        Value::Array(a) => {
            for e in a {
                let s = go_sprint(e);
                let (host, ip) = s.split_once('=').or_else(|| s.split_once(':')).ok_or_else(|| anyhow!("invalid additional host, missing IP: {}", s))?;
                list.entry(host.to_string()).or_default().extend(ip.split(',').map(String::from));
            }
        }
        other => bail!("unexpected value type {} for extra_hosts", go_type_name(other)),
    }
    for (host, ips) in list.iter_mut() {
        if host.is_empty() || host.contains([':', '=']) {
            bail!("bad host name '{}'", host);
        }
        for ip in ips.iter_mut() {
            if ip.len() > 2 && ip.starts_with('[') && ip.ends_with(']') {
                *ip = ip[1..ip.len() - 1].to_string();
            }
        }
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn go_durations_round_trip() {
        for (s, ns, back) in [("1m30s", 90_000_000_000i64, "1m30s"), ("1h2m3s", 3_723_000_000_000, "1h2m3s"), ("500ms", 500_000_000, "500ms"), ("1us", 1_000, "1µs"), ("2h", 7_200_000_000_000, "2h0m0s"), ("1.5s", 1_500_000_000, "1.5s"), ("0", 0, "0s"), ("90s", 90_000_000_000, "1m30s")] {
            assert_eq!(parse_go_duration(s).unwrap(), ns, "{}", s);
            assert_eq!(go_duration(ns), back, "{}", s);
        }
        assert_eq!(parse_go_duration("10").unwrap_err().to_string(), "time: missing unit in duration \"10\"");
    }

    #[test]
    fn sizes_parse_like_go_units() {
        assert_eq!(ram_in_bytes("1g").unwrap(), 1 << 30);
        assert_eq!(ram_in_bytes("1.5g").unwrap(), 1_610_612_736);
        assert_eq!(ram_in_bytes("100k").unwrap(), 102_400);
        assert_eq!(ram_in_bytes("500mb").unwrap(), 524_288_000);
        assert_eq!(ram_in_bytes("2 MiB").unwrap(), 2 << 20);
        assert!(ram_in_bytes("1x").is_err());
    }

    #[test]
    fn floats_format_like_go() {
        assert_eq!(go_format_g(1_000_000.0, false), "1e+06");
        assert_eq!(go_format_g(123_456.0, false), "123456");
        assert_eq!(go_format_g(0.5, true), "0.5");
        assert_eq!(go_json_float(0.3, true), "0.3");
        assert_eq!(go_json_float(1e-7, false), "1e-7");
        assert_eq!(go_json_float(2.0, true), "2");
    }

    #[test]
    fn shellwords_stop_at_shell_operators() {
        assert_eq!(shellwords("echo a; echo b").unwrap(), vec!["echo", "a"]);
        assert_eq!(shellwords(r#"sh -c 'x y' "z w" a\ b"#).unwrap(), vec!["sh", "-c", "x y", "z w", "a b"]);
        assert_eq!(shellwords("").unwrap(), Vec::<String>::new());
        assert_eq!(shellwords("a | b > c").unwrap(), vec!["a"]);
    }

    #[test]
    fn hosts_lists_accept_both_separators() {
        let h = hosts_list(&json!(["somehost:162.242.195.82", "other=1.2.3.4", "v6:::1", "multi=1.1.1.1,[::2]"])).unwrap();
        assert_eq!(h["somehost"], vec!["162.242.195.82"]);
        assert_eq!(h["v6"], vec!["::1"]);
        assert_eq!(h["multi"], vec!["1.1.1.1", "::2"]);
    }

    #[test]
    fn struct_order_and_omitempty_follow_compose_go() {
        let svc = json!({"image": "x", "command": null, "ports": [{"target": 80, "mode": "ingress", "protocol": "tcp"}], "deploy": {"replicas": 2}});
        let g = decode_rec(SERVICE, &svc, "a").unwrap();
        let j = to_go_json(&encode(&T::Rec(SERVICE), &g, Fmt::Json));
        assert_eq!(j, "{\n  \"command\": null,\n  \"deploy\": {\n    \"replicas\": 2,\n    \"resources\": {},\n    \"placement\": {}\n  },\n  \"entrypoint\": null,\n  \"image\": \"x\",\n  \"ports\": [\n    {\n      \"mode\": \"ingress\",\n      \"target\": 80,\n      \"protocol\": \"tcp\"\n    }\n  ]\n}");
        let y = crate::compose_yaml::to_yaml(&encode(&T::Rec(SERVICE), &g, Fmt::Yaml));
        assert_eq!(y, "deploy:\n  replicas: 2\nimage: x\nports:\n  - mode: ingress\n    target: 80\n    protocol: tcp\n");
    }
}
