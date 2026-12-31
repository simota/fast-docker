use crate::container::{Container, Spec};
use crate::copyplan::{Conflict, Plan};
use crate::image::{self, History, ImageConfig};
use crate::layer::Source;
use crate::mounts;
use crate::network;
use crate::ops;
use crate::reference::Reference;
use crate::runtime;
use crate::transfer::{self, tempfile_path::TempPath};
use crate::util::{self, close};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub struct BuildOpts {
    pub tags: Vec<String>,
    pub attest_names: Vec<String>,
    pub provenance: Option<String>,
    pub sbom: Option<String>,
    pub dockerfile: Option<String>,
    pub build_args: Vec<String>,
    pub no_cache: bool,
    pub quiet: bool,
    pub target: Option<String>,
    pub labels: Vec<String>,
    pub platform: Option<String>,
    pub pull: bool,
    pub context: String,
    pub secrets: Vec<String>,
    pub ssh: Vec<String>,
    pub session: Option<std::sync::Arc<dyn BuildSession>>,
    pub named_contexts: Vec<(String, NamedContext)>,
    pub extra_hosts: Vec<String>,
}

pub enum NamedContext {
    Image(String),
    Dir(PathBuf),
}

pub fn parse_named_context(spec: &str) -> Result<(String, NamedContext)> {
    let (name, value) = spec.split_once('=').ok_or_else(|| anyhow!("invalid build context {:?}: expected name=value", spec))?;
    let ctx = match value.strip_prefix("docker-image://") {
        Some(r) => NamedContext::Image(r.to_string()),
        None if value.contains("://") => bail!("build context {:?}: only local directories and docker-image:// are supported by fast-docker", name),
        None => NamedContext::Dir(std::path::absolute(value)?),
    };
    Ok((name.to_string(), ctx))
}

pub trait BuildSession: Send + Sync {
    fn secret(&self, id: &str) -> Result<Option<Vec<u8>>>;
    fn ssh_agent(&self, id: &str) -> Result<Option<PathBuf>>;
    fn step(&self, name: &str);
    fn completed_status(&self, id: &str);
    fn cached(&self);
}

struct StepMounts {
    mounts: Vec<crate::container::Mount>,
    env: Vec<String>,
    created: Vec<String>,
    _temps: Vec<TempPath>,
}

fn parse_kv_list(spec: &str) -> Vec<(String, String)> {
    spec.split(',').filter(|s| !s.is_empty()).map(|kv| match kv.split_once('=') {
        Some((k, v)) => (k.trim().to_string(), v.trim().to_string()),
        None => (kv.trim().to_string(), "true".to_string()),
    }).collect()
}

pub fn platform_args(platform: Option<&str>) -> HashMap<String, String> {
    let (host_arch, host_variant) = image::host_platform();
    let (arch, variant) = image::parse_platform(platform);
    let fmt = |a: &str, v: &Option<String>| match v {
        Some(v) if a != "arm64" || v != "v8" => format!("linux/{}/{}", a, v),
        _ => format!("linux/{}", a),
    };
    let mut m = HashMap::new();
    m.insert("TARGETPLATFORM".into(), fmt(&arch, &variant));
    m.insert("TARGETOS".into(), "linux".into());
    m.insert("TARGETARCH".into(), arch.clone());
    m.insert("TARGETVARIANT".into(), variant.clone().unwrap_or_default());
    m.insert("BUILDPLATFORM".into(), fmt(&host_arch, &host_variant));
    m.insert("BUILDOS".into(), "linux".into());
    m.insert("BUILDARCH".into(), host_arch.clone());
    m.insert("BUILDVARIANT".into(), host_variant.unwrap_or_default());
    m
}

#[derive(Debug, Clone)]
pub struct Instruction {
    pub keyword: String,
    pub start: usize,
    pub end: usize,
    pub comments: Vec<String>,
    pub empty_continuation: bool,
    pub cmd: String,
    pub flags: Vec<(String, String)>,
    pub args: String,
    pub heredocs: Vec<(String, String)>,
    pub original: String,
}

pub fn split_words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                } else {
                    cur.push(c);
                }
            }
            None => {
                if c.is_whitespace() {
                    if in_word {
                        out.push(std::mem::take(&mut cur));
                        in_word = false;
                    }
                    continue;
                }
                in_word = true;
                if c == '"' || c == '\'' {
                    quote = Some(c);
                } else if c == '\\' {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                } else {
                    cur.push(c);
                }
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

pub fn parse_directives(src: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for l in src.lines() {
        let Some(d) = l.trim().strip_prefix('#') else { break };
        let Some((k, v)) = d.split_once('=') else { break };
        out.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
    }
    out
}

const BUILD_CACHE_SCHEMA: &str = "copy-parents-exclude";

const INSTRUCTIONS: [&str; 18] = ["FROM", "RUN", "CMD", "LABEL", "MAINTAINER", "EXPOSE", "ENV", "ADD", "COPY", "ENTRYPOINT", "VOLUME", "USER", "WORKDIR", "ARG", "ONBUILD", "STOPSIGNAL", "HEALTHCHECK", "SHELL"];

pub fn parse_dockerfile(src: &str) -> Result<Vec<Instruction>> {
    let mut escape = '\\';
    let lines: Vec<&str> = src.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim();
        if let Some(d) = t.strip_prefix('#') {
            let d = d.trim();
            if let Some((k, v)) = d.split_once('=') {
                if k.trim().eq_ignore_ascii_case("escape") {
                    escape = v.trim().chars().next().unwrap_or('\\');
                }
                i += 1;
                continue;
            }
        }
        break;
    }
    let mut out = Vec::new();
    let mut comments: Vec<String> = Vec::new();
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let start = i;
        let t = line.trim();
        if t.is_empty() {
            comments.clear();
            continue;
        }
        if let Some(c) = t.strip_prefix('#') {
            comments.push(c.trim().to_string());
            continue;
        }
        let mut empty_continuation = false;
        let mut full = String::new();
        let mut cur = t.to_string();
        loop {
            let trimmed = cur.trim_end();
            if trimmed.ends_with(escape) {
                full.push_str(&trimmed[..trimmed.len() - escape.len_utf8()]);
                loop {
                    if i >= lines.len() {
                        cur = String::new();
                        break;
                    }
                    let nl = lines[i];
                    i += 1;
                    let nt = nl.trim();
                    if nt.is_empty() {
                        empty_continuation = true;
                        continue;
                    }
                    if nt.starts_with('#') {
                        continue;
                    }
                    cur = nl.to_string();
                    break;
                }
                if cur.is_empty() {
                    break;
                }
            } else {
                full.push_str(&cur);
                break;
            }
        }
        let full = full.trim().to_string();
        let (keyword, rest) = full.split_once(char::is_whitespace).unwrap_or((&full, ""));
        let keyword = keyword.to_string();
        let cmd = keyword.to_ascii_uppercase();
        if !INSTRUCTIONS.contains(&cmd.as_str()) {
            bail!("dockerfile parse error on line {}: unknown instruction: {}", start, keyword);
        }
        let mut rest = rest.trim().to_string();
        let mut flags = Vec::new();
        while rest.starts_with("--") {
            let (flag, r) = rest.split_once(char::is_whitespace).unwrap_or((&rest, ""));
            let f = flag.trim_start_matches("--");
            let (k, v) = f.split_once('=').unwrap_or((f, "true"));
            flags.push((k.to_string(), v.to_string()));
            rest = r.trim().to_string();
        }
        let mut heredocs = Vec::new();
        if !rest.starts_with('[') {
            let mut search = rest.clone();
            while let Some(pos) = search.find("<<") {
                let after = &search[pos + 2..];
                let strip_tabs = after.starts_with('-');
                let after = after.trim_start_matches('-');
                let name: String = after.chars().take_while(|c| !c.is_whitespace()).collect();
                let tag = name.trim_matches(|c| c == '"' || c == '\'').to_string();
                if tag.is_empty() || !tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    break;
                }
                let mut body = String::new();
                while i < lines.len() {
                    let l = lines[i];
                    i += 1;
                    let cmp = if strip_tabs { l.trim_start_matches('\t') } else { l };
                    if cmp.trim_end() == tag {
                        break;
                    }
                    body.push_str(cmp);
                    body.push('\n');
                }
                heredocs.push((tag, body));
                search = after[name.len()..].to_string();
            }
        }
        out.push(Instruction { keyword, start, end: i, comments: std::mem::take(&mut comments), empty_continuation, cmd, flags, args: rest, heredocs, original: full.clone() });
    }
    Ok(out)
}

pub fn expand(s: &str, vars: &HashMap<String, String>) -> String {
    let mut out = String::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut in_single = false;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            in_single = !in_single;
        }
        if c == '\\' && i + 1 < chars.len() && chars[i + 1] == '$' {
            out.push('$');
            i += 2;
            continue;
        }
        if c != '$' || in_single || i + 1 >= chars.len() {
            out.push(c);
            i += 1;
            continue;
        }
        if chars[i + 1] == '{' {
            if let Some(end) = chars[i + 2..].iter().position(|&x| x == '}') {
                let inner: String = chars[i + 2..i + 2 + end].iter().collect();
                i += 3 + end;
                let (name, op, word) = if let Some(p) = inner.find(":-") {
                    (&inner[..p], ":-", &inner[p + 2..])
                } else if let Some(p) = inner.find(":+") {
                    (&inner[..p], ":+", &inner[p + 2..])
                } else {
                    (&inner[..], "", "")
                };
                let val = vars.get(name).cloned().unwrap_or_default();
                out.push_str(&match op {
                    ":-" if val.is_empty() => expand(word, vars),
                    ":+" if !val.is_empty() => expand(word, vars),
                    ":+" => String::new(),
                    _ => val,
                });
                continue;
            }
        }
        let name: String = chars[i + 1..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == '_').collect();
        if name.is_empty() {
            out.push(c);
            i += 1;
            continue;
        }
        out.push_str(&vars.get(&name).cloned().unwrap_or_default());
        i += 1 + name.len();
    }
    out
}

fn parse_kv(args: &str, vars: &HashMap<String, String>) -> Vec<(String, String)> {
    let words = split_words(args);
    if !words.is_empty() && !words[0].contains('=') {
        let (k, v) = args.trim().split_once(char::is_whitespace).unwrap_or((args.trim(), ""));
        return vec![(k.to_string(), expand(v.trim(), vars))];
    }
    let raw_words = split_raw(args);
    raw_words
        .iter()
        .filter_map(|w| {
            let (k, v) = w.split_once('=')?;
            let v = expand(v, vars);
            let v = split_words(&v).join(" ");
            let v = if v.is_empty() && w.ends_with("=\"\"") { String::new() } else { v };
            Some((k.to_string(), v))
        })
        .collect()
}

fn split_raw(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                cur.push(c);
                if c == '\\' && q == '"' {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                } else if c == q {
                    quote = None;
                }
            }
            None => {
                if c.is_whitespace() {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                } else {
                    if c == '"' || c == '\'' {
                        quote = Some(c);
                    }
                    if c == '\\' {
                        cur.push(c);
                        if let Some(n) = chars.next() {
                            cur.push(n);
                        }
                        continue;
                    }
                    cur.push(c);
                }
            }
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn json_or_shell(args: &str, shell: &[String]) -> (Vec<String>, bool) {
    let t = args.trim();
    if t.starts_with('[') {
        if let Ok(v) = serde_json::from_str::<Vec<String>>(t) {
            return (v, true);
        }
    }
    let mut v = shell.to_vec();
    v.push(t.to_string());
    (v, false)
}

fn default_shell(cfg: &ImageConfig) -> Vec<String> {
    cfg.config.shell.clone().unwrap_or_else(|| vec!["/bin/sh".into(), "-c".into()])
}

fn env_map(cfg: &ImageConfig) -> HashMap<String, String> {
    cfg.config
        .env
        .clone()
        .unwrap_or_default()
        .iter()
        .filter_map(|e| e.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect()
}

fn set_env(cfg: &mut ImageConfig, k: &str, v: &str) {
    let mut env = cfg.config.env.clone().unwrap_or_default();
    let entry = format!("{}={}", k, v);
    match env.iter().position(|e| e.split('=').next() == Some(k)) {
        Some(p) => env[p] = entry,
        None => env.push(entry),
    }
    cfg.config.env = Some(env);
}

pub fn apply_config_instruction(cfg: &mut ImageConfig, cmd: &str, args: &str, vars: &HashMap<String, String>) -> Result<bool> {
    let shell = default_shell(cfg);
    match cmd {
        "CMD" => {
            let (v, _) = json_or_shell(args, &shell);
            cfg.config.cmd = Some(v);
        }
        "ENTRYPOINT" => {
            let (v, _) = json_or_shell(args, &shell);
            cfg.config.entrypoint = Some(v);
            cfg.config.cmd = None;
        }
        "ENV" => {
            let mut all = env_map(cfg);
            all.extend(vars.clone());
            for (k, v) in parse_kv(args, &all) {
                set_env(cfg, &k, &v);
                all.insert(k, v);
            }
        }
        "LABEL" => {
            let mut labels = cfg.config.labels.clone().unwrap_or_default();
            for (k, v) in parse_kv(args, vars) {
                labels.insert(k, v);
            }
            cfg.config.labels = Some(labels);
        }
        "EXPOSE" => {
            let mut ports = cfg.config.exposed_ports.clone().unwrap_or_default();
            for p in split_words(&expand(args, vars)) {
                let p = if p.contains('/') { p } else { format!("{}/tcp", p) };
                ports.insert(p, json!({}));
            }
            cfg.config.exposed_ports = Some(ports);
        }
        "VOLUME" => {
            let mut vols = cfg.config.volumes.clone().unwrap_or_default();
            let t = expand(args.trim(), vars);
            let list: Vec<String> = if t.starts_with('[') { serde_json::from_str(&t).unwrap_or_default() } else { split_words(&t) };
            for v in list {
                vols.insert(v, json!({}));
            }
            cfg.config.volumes = Some(vols);
        }
        "WORKDIR" => {
            let w = expand(args.trim(), vars);
            let w = if w.starts_with('/') {
                w
            } else {
                let base = if cfg.config.working_dir.is_empty() { "/".to_string() } else { cfg.config.working_dir.clone() };
                Path::new(&base).join(w).to_string_lossy().to_string()
            };
            cfg.config.working_dir = w;
        }
        "USER" => cfg.config.user = expand(args.trim(), vars),
        "STOPSIGNAL" => cfg.config.stop_signal = Some(expand(args.trim(), vars)),
        "SHELL" => {
            let v: Vec<String> = serde_json::from_str(args.trim()).context("SHELL requires the arguments to be in JSON form")?;
            cfg.config.shell = Some(v);
        }
        "MAINTAINER" => cfg.author = Some(args.trim().to_string()),
        "HEALTHCHECK" => {
            let t = args.trim();
            if t.eq_ignore_ascii_case("NONE") {
                cfg.config.healthcheck = Some(json!({"Test": ["NONE"]}));
            } else {
                let rest = t.trim_start_matches("CMD").trim_start_matches("cmd").trim();
                let test = if rest.starts_with('[') {
                    let mut v: Vec<String> = serde_json::from_str(rest).unwrap_or_default();
                    v.insert(0, "CMD".into());
                    v
                } else {
                    vec!["CMD-SHELL".into(), rest.to_string()]
                };
                cfg.config.healthcheck = Some(json!({"Test": test}));
            }
        }
        "ONBUILD" => {
            let mut ob = cfg.config.extra.get("OnBuild").and_then(|v| v.as_array().cloned()).unwrap_or_default();
            ob.push(json!(args.trim()));
            cfg.config.extra.insert("OnBuild".into(), json!(ob));
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// `.dockerignore` rules: patterns in order, later ones (and `!` negations)
/// overriding earlier ones. Shared with `compose watch`, which applies a
/// service's build-context rules and its own `ignore` lists the same way.
#[derive(Clone)]
pub(crate) struct Ignore {
    patterns: Vec<(bool, String)>,
}

pub fn glob_match(pattern: &str, path: &str) -> bool {
    fn m(p: &[char], s: &[char]) -> bool {
        if p.is_empty() {
            return s.is_empty();
        }
        if p.len() >= 2 && p[0] == '*' && p[1] == '*' {
            let rest = if p.len() > 2 && p[2] == '/' { &p[3..] } else { &p[2..] };
            for i in 0..=s.len() {
                if (i == 0 || s[i - 1] == '/' || rest.is_empty()) && m(rest, &s[i..]) {
                    return true;
                }
            }
            return false;
        }
        match p[0] {
            '*' => {
                for i in 0..=s.len() {
                    if i > 0 && s[i - 1] == '/' {
                        break;
                    }
                    if m(&p[1..], &s[i..]) {
                        return true;
                    }
                }
                false
            }
            '?' => !s.is_empty() && s[0] != '/' && m(&p[1..], &s[1..]),
            '[' => {
                if s.is_empty() {
                    return false;
                }
                let end = match p.iter().position(|&c| c == ']') {
                    Some(e) => e,
                    None => return false,
                };
                let class = &p[1..end];
                let (neg, class) = if class.first() == Some(&'^') || class.first() == Some(&'!') { (true, &class[1..]) } else { (false, class) };
                let mut hit = false;
                let mut k = 0;
                while k < class.len() {
                    if k + 2 < class.len() && class[k + 1] == '-' {
                        if s[0] >= class[k] && s[0] <= class[k + 2] {
                            hit = true;
                        }
                        k += 3;
                    } else {
                        if s[0] == class[k] {
                            hit = true;
                        }
                        k += 1;
                    }
                }
                hit != neg && m(&p[end + 1..], &s[1..])
            }
            '\\' if p.len() > 1 => !s.is_empty() && s[0] == p[1] && m(&p[2..], &s[1..]),
            c => !s.is_empty() && s[0] == c && m(&p[1..], &s[1..]),
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = path.chars().collect();
    m(&p, &s)
}

impl Ignore {
    pub(crate) fn load(ctx: &Path, dockerfile_name: &str) -> Ignore {
        let specific = ctx.join(format!("{}.dockerignore", dockerfile_name));
        let content = fs::read_to_string(&specific).or_else(|_| fs::read_to_string(ctx.join(".dockerignore"))).unwrap_or_default();
        Ignore::parse(content.lines())
    }

    pub(crate) fn parse<'a>(lines: impl Iterator<Item = &'a str>) -> Ignore {
        let patterns = lines
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| {
                let (neg, p) = match l.strip_prefix('!') {
                    Some(p) => (true, p.trim()),
                    None => (false, l),
                };
                let p = p.trim_start_matches("./").trim_start_matches('/').trim_end_matches('/');
                (neg, p.to_string())
            })
            .collect();
        Ignore { patterns }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    pub(crate) fn excluded(&self, rel: &str) -> bool {
        let mut ex = false;
        for (neg, p) in &self.patterns {
            let mut hit = glob_match(p, rel);
            if !hit {
                let mut prefix = String::new();
                for comp in rel.split('/') {
                    if !prefix.is_empty() {
                        prefix.push('/');
                    }
                    prefix.push_str(comp);
                    if prefix.len() < rel.len() && glob_match(p, &prefix) {
                        hit = true;
                        break;
                    }
                }
            }
            if hit {
                ex = !neg;
            }
        }
        ex
    }
}

struct Stage {
    name: Option<String>,
    config: ImageConfig,
}

enum Placement {
    Context { from: PathBuf, rel: String, to: PathBuf },
    Image { layers: Vec<PathBuf>, rel: PathBuf, to: PathBuf },
    Archive { from: PathBuf, kind: &'static str, to: PathBuf },
}

struct Builder<'a> {
    opts: &'a BuildOpts,
    ctx: PathBuf,
    ignore: Ignore,
    build_args: HashMap<String, String>,
    stages: Vec<Stage>,
    out: Box<dyn Write + 'a>,
    cache_dir: PathBuf,
    named: HashMap<String, ImageConfig>,
    vertex: StageSteps,
    deps: Vec<(String, String)>,
}

#[derive(Default)]
struct StageSteps {
    label: String,
    done: usize,
    total: usize,
}

fn buildkit_ref() -> String {
    let alphabet = b"0123456789abcdefghijklmnopqrstuvwxyz";
    hex::decode(util::random_id()).expect("random_id is hex").iter().take(25).map(|b| alphabet[*b as usize % 36] as char).collect()
}

fn is_fs_step(cmd: &str) -> bool {
    matches!(cmd, "RUN" | "COPY" | "ADD" | "WORKDIR")
}

pub fn cache_dir() -> PathBuf {
    util::root().join("buildcache")
}

pub fn cached_layers() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(cache_dir()) {
        for e in rd.flatten() {
            if let Ok(cfg) = util::read_json::<ImageConfig>(&e.path()) {
                out.extend(cfg.rootfs.diff_ids);
            }
        }
    }
    out
}

pub fn cache_records() -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(cache_dir()) else { return out };
    for e in rd.flatten() {
        let Ok(cfg) = util::read_json::<ImageConfig>(&e.path()) else { continue };
        let name = e.file_name().to_string_lossy().to_string();
        let md = e.metadata().ok();
        let nanos = |t: Option<std::time::SystemTime>| t.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos() as i128);
        // mtime is refreshed on every cache hit; the birth time (where the
        // filesystem keeps one) is the creation.
        let modified = nanos(md.as_ref().and_then(|m| m.modified().ok())).unwrap_or(0);
        let created = nanos(md.as_ref().and_then(|m| m.created().ok())).unwrap_or(modified);
        let last = cfg.history.last();
        let size = match (last, cfg.rootfs.diff_ids.last()) {
            (Some(h), Some(d)) if !h.empty_layer => image::layer_size(d),
            _ => 0,
        };
        out.push(json!({
            "ID": name.chars().take(25).collect::<String>(),
            "Type": "regular",
            "Description": last.and_then(|h| h.created_by.clone()).unwrap_or_default(),
            "InUse": false,
            "Shared": false,
            "Size": size,
            "CreatedAt": util::rfc3339(created),
            "LastUsedAt": util::rfc3339(modified),
            "UsageCount": 1,
        }));
    }
    out
}

/// What `builder prune`, `POST /build/prune` and `system prune` remove from
/// the build cache.
#[derive(Debug, Default)]
pub struct CachePrune {
    /// Only records last used before this time (`until` filter).
    pub until: Option<i128>,
    /// Only records whose ID starts with one of these (`id` filter).
    pub ids: Vec<String>,
    /// Only records whose type is one of these (`type` filter).
    pub types: Vec<String>,
    /// Only records whose description contains one of these (`description`).
    pub descriptions: Vec<String>,
    /// A filter no record can match (`inuse=true`, `shared=true`, `parent`):
    /// fast-docker's cache records are never in use, shared or parented.
    pub none: bool,
    /// Keep this many bytes, deleting the least recently used records first.
    pub keep_storage: u64,
    /// `(key, value)` conditions that must all hold (BuildKit filter
    /// expressions): `id` prefix, `type` equality, `description` substring.
    pub all_of: Vec<(String, String)>,
}

/// Filter keys moby accepts for build cache pruning.
pub const CACHE_PRUNE_KEYS: [&str; 8] = ["description", "id", "inuse", "parent", "private", "shared", "type", "until"];

impl CachePrune {
    pub fn from_filters(f: &crate::filters::Filters, keep_storage: u64) -> Result<CachePrune> {
        f.validate(&CACHE_PRUNE_KEYS)?;
        let until = f
            .values("until")
            .last()
            .map(|u| crate::events::parse_time(u).ok_or_else(|| crate::errdefs::invalid_parameter(format!("invalid filter 'until={}'", u))))
            .transpose()?;
        let none = f.bool_value("inuse")? == Some(true) || f.bool_value("shared")? == Some(true) || f.bool_value("private")? == Some(false) || !f.values("parent").is_empty();
        Ok(CachePrune { until, ids: f.values("id").to_vec(), types: f.values("type").to_vec(), descriptions: f.values("description").to_vec(), none, keep_storage, all_of: Vec::new() })
    }

    /// Whether a [`cache_records`] entry is selected by the filters (the
    /// `keep_storage` budget aside).
    pub fn matches(&self, r: &serde_json::Value) -> bool {
        let id = r["ID"].as_str().unwrap_or_default();
        self.selects(r, id, util::parse_rfc3339(r["LastUsedAt"].as_str().unwrap_or_default()).unwrap_or(0))
    }

    /// `name` is the record's full ID: [`cache_records`] shows 25 characters,
    /// BuildKit clients all 64, and an `id` filter may be a prefix of either.
    fn selects(&self, r: &serde_json::Value, name: &str, last_used: i128) -> bool {
        let s = |k: &str| r[k].as_str().unwrap_or_default().to_string();
        !self.none
            && self.until.is_none_or(|u| last_used < u)
            && (self.ids.is_empty() || self.ids.iter().any(|i| name.starts_with(i.as_str())))
            && (self.types.is_empty() || self.types.contains(&s("Type")))
            && (self.descriptions.is_empty() || self.descriptions.iter().any(|d| s("Description").contains(d.as_str())))
            && self.all_of.iter().all(|(k, v)| match k.as_str() {
                "id" => name.starts_with(v.as_str()),
                "type" => s("Type") == *v,
                "description" => s("Description").contains(v.as_str()),
                _ => false,
            })
    }
}

/// The build cache records a prune removes, least recently used first: the
/// record file and its [`cache_records`] entry. Stops once what remains fits
/// in `keep_storage`.
pub fn select_cache(p: &CachePrune) -> Vec<(PathBuf, serde_json::Value)> {
    let mut entries: Vec<(PathBuf, String, serde_json::Value, i128, u64)> = Vec::new();
    if let Ok(rd) = fs::read_dir(cache_dir()) {
        let records: HashMap<String, serde_json::Value> = cache_records().into_iter().map(|r| (r["ID"].as_str().unwrap_or_default().to_string(), r)).collect();
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Some(r) = records.get(&name.chars().take(25).collect::<String>()) else { continue };
            let used = util::parse_rfc3339(r["LastUsedAt"].as_str().unwrap_or_default()).unwrap_or(0);
            let size = r["Size"].as_u64().unwrap_or(0);
            entries.push((e.path(), name, r.clone(), used, size));
        }
    }
    select_entries(p, entries)
}

/// The selection of [`select_cache`] over `(record file, full name, record,
/// last used, size)` entries: matching records, least recently used first,
/// until what remains fits in `keep_storage`.
#[allow(clippy::type_complexity)]
pub(crate) fn select_entries(p: &CachePrune, mut entries: Vec<(PathBuf, String, serde_json::Value, i128, u64)>) -> Vec<(PathBuf, serde_json::Value)> {
    let mut total: u64 = entries.iter().map(|e| e.4).sum();
    entries.sort_by(|a, b| a.3.cmp(&b.3).then_with(|| a.1.cmp(&b.1)));
    let mut out = Vec::new();
    for (path, name, r, used, size) in entries {
        if p.keep_storage > 0 && total <= p.keep_storage {
            break;
        }
        if p.selects(&r, &name, used) {
            total = total.saturating_sub(size);
            out.push((path, r));
        }
    }
    out
}

/// Removes the selected build cache records and the layers only they
/// referenced. Returns the removed record IDs (as [`cache_records`] reports
/// them) and the bytes reclaimed.
pub fn prune_cache(p: &CachePrune) -> Result<(Vec<String>, u64)> {
    let mut deleted = Vec::new();
    for (path, r) in select_cache(p) {
        match fs::remove_file(&path) {
            Ok(()) => deleted.push(r["ID"].as_str().unwrap_or_default().to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("remove build cache record {}", path.display())),
        }
    }
    let freed = if deleted.is_empty() { 0 } else { image::gc_layers()? };
    Ok((deleted, freed))
}

fn config_id(cfg: &ImageConfig) -> Result<String> {
    image::store_blob(&serde_json::to_vec(cfg)?)
}

fn short(id: &str) -> &str {
    &id.trim_start_matches("sha256:")[..12]
}

fn hash_path(h: &mut Sha256, p: &Path, rel: &str) -> Result<()> {
    let md = fs::symlink_metadata(p)?;
    h.update(rel.as_bytes());
    h.update(md.mode().to_le_bytes());
    if md.is_file() {
        let mut f = fs::File::open(p)?;
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
    } else if md.file_type().is_symlink() {
        h.update(fs::read_link(p)?.to_string_lossy().as_bytes());
    }
    Ok(())
}

fn merged_lookup(layers: &[PathBuf], rel: &Path) -> Option<(usize, fs::Metadata)> {
    for (i, l) in layers.iter().enumerate() {
        let p = l.join(rel);
        if let Ok(md) = fs::symlink_metadata(&p) {
            if std::os::unix::fs::FileTypeExt::is_char_device(&md.file_type()) && md.rdev() == 0 {
                return None;
            }
            return Some((i, md));
        }
        let mut cur = PathBuf::new();
        for comp in rel.parent().map(|p| p.components().collect::<Vec<_>>()).unwrap_or_default() {
            cur.push(comp);
            if get_opaque(&l.join(&cur)) {
                return None;
            }
        }
    }
    None
}

fn get_opaque(p: &Path) -> bool {
    let c = util::cpath(p);
    let n = util::cstr(crate::rootless::opaque_xattr());
    let mut b = [0u8; 4];
    let r = unsafe { libc::lgetxattr(c.as_ptr(), n.as_ptr(), b.as_mut_ptr() as *mut _, b.len()) };
    r == 1 && b[0] == b'y'
}

fn merged_copy(layers: &[PathBuf], rel: &Path, dst: &Path) -> Result<()> {
    let (idx, md) = merged_lookup(layers, rel).ok_or_else(|| anyhow!("{}: not found", rel.display()))?;
    let src = layers[idx].join(rel);
    if !md.is_dir() {
        return mounts::copy_tree(&src, dst);
    }
    fs::create_dir_all(dst)?;
    for n in merged_names(&layers[idx..], rel)? {
        let child = rel.join(&n);
        if merged_lookup(&layers[idx..], &child).is_some() {
            merged_copy(&layers[idx..], &child, &dst.join(&n))?;
        }
    }
    fs::set_permissions(dst, fs::Permissions::from_mode(md.mode() & 0o7777))?;
    let c = util::cpath(dst);
    unsafe { libc::lchown(c.as_ptr(), md.uid(), md.gid()) };
    Ok(())
}

fn plan_merged(plan: &mut Plan, layers: &[PathBuf], rel: &Path, to: &Path) -> Result<Result<(), Conflict>> {
    let (idx, md) = merged_lookup(layers, rel).ok_or_else(|| anyhow!("{}: not found", rel.display()))?;
    if !md.is_dir() {
        return Ok(plan.put(&layers[idx].join(rel), &md, to, md.uid(), md.gid()));
    }
    if plan.dir(to).is_err() {
        return Ok(Err(Conflict));
    }
    for name in merged_names(&layers[idx..], rel)? {
        let child = rel.join(&name);
        if merged_lookup(&layers[idx..], &child).is_some() && plan_merged(plan, &layers[idx..], &child, &to.join(&name))?.is_err() {
            return Ok(Err(Conflict));
        }
    }
    Ok(plan.set_dir(to, md.mode(), md.uid(), md.gid()))
}

fn merged_names(layers: &[PathBuf], rel: &Path) -> Result<std::collections::BTreeSet<std::ffi::OsString>> {
    let mut names = std::collections::BTreeSet::new();
    for l in layers {
        let d = l.join(rel);
        match fs::symlink_metadata(&d) {
            Ok(m) if m.is_dir() => {
                for e in fs::read_dir(&d)?.flatten() {
                    names.insert(e.file_name());
                }
                if get_opaque(&d) {
                    break;
                }
            }
            _ => break,
        }
    }
    Ok(names)
}

pub fn flatten_image(id: &str, dst: &Path) -> Result<()> {
    let cfg: ImageConfig = serde_json::from_slice(&image::read_blob(id)?)?;
    let layers: Vec<PathBuf> = cfg.rootfs.diff_ids.iter().rev().map(|d| image::layer_dir(d)).collect();
    if layers.is_empty() {
        return Ok(fs::create_dir_all(dst)?);
    }
    merged_copy(&layers, Path::new(""), dst)
}

fn merged_read(layers: &[PathBuf], rel: &str) -> String {
    match merged_lookup(layers, Path::new(rel)) {
        Some((i, _)) => fs::read_to_string(layers[i].join(rel)).unwrap_or_default(),
        None => String::new(),
    }
}

fn resolve_chown(spec: &str, layers: &[PathBuf]) -> Result<(u32, u32)> {
    let (u, g) = spec.split_once(':').unwrap_or((spec, spec));
    let passwd = merged_read(layers, "etc/passwd");
    let group = merged_read(layers, "etc/group");
    let find = |db: &str, name: &str, field: usize| -> Option<u32> {
        db.lines().find_map(|l| {
            let p: Vec<&str> = l.split(':').collect();
            if p.len() > field && p[0] == name { p[field].parse().ok() } else { None }
        })
    };
    let uid = u.parse().ok().or_else(|| find(&passwd, u, 2)).ok_or_else(|| anyhow!("unable to find user {}", u))?;
    let gid = if spec.contains(':') {
        g.parse().ok().or_else(|| find(&group, g, 2)).ok_or_else(|| anyhow!("unable to find group {}", g))?
    } else {
        u.parse().ok().or_else(|| find(&passwd, u, 3)).unwrap_or(uid)
    };
    Ok((uid, gid))
}

fn chown_tree(p: &Path, uid: u32, gid: u32) {
    let c = util::cpath(p);
    unsafe { libc::lchown(c.as_ptr(), uid, gid) };
    if let Ok(md) = fs::symlink_metadata(p) {
        if md.is_dir() {
            if let Ok(rd) = fs::read_dir(p) {
                for e in rd.flatten() {
                    chown_tree(&e.path(), uid, gid);
                }
            }
        }
    }
}

fn chmod_tree(p: &Path, mode: u32) {
    if let Ok(md) = fs::symlink_metadata(p) {
        if md.file_type().is_symlink() {
            return;
        }
        let _ = fs::set_permissions(p, fs::Permissions::from_mode(mode));
        if md.is_dir() {
            if let Ok(rd) = fs::read_dir(p) {
                for e in rd.flatten() {
                    chmod_tree(&e.path(), mode);
                }
            }
        }
    }
}

fn is_archive(p: &Path) -> Option<&'static str> {
    let mut f = fs::File::open(p).ok()?;
    let mut head = [0u8; 262];
    let n = f.read(&mut head).ok()?;
    if n >= 2 && head[..2] == [0x1f, 0x8b] {
        return Some("gzip");
    }
    if n >= 4 && head[..4] == [0x28, 0xb5, 0x2f, 0xfd] {
        return Some("zstd");
    }
    if n >= 262 && &head[257..262] == b"ustar" {
        return Some("tar");
    }
    None
}

impl Builder<'_> {
    fn say(&mut self, s: &str) {
        if !self.opts.quiet && self.opts.session.is_none() {
            let _ = writeln!(self.out, "{}", s);
            let _ = self.out.flush();
        }
    }

    fn step(&mut self, n: usize, total: usize, ins: &Instruction, vars: &HashMap<String, String>) {
        if self.opts.session.is_none() {
            self.say(&format!("Step {}/{} : {}", n, total, ins.original));
        } else if is_fs_step(&ins.cmd) {
            self.stage_vertex(&expand(&ins.original, vars));
        }
    }

    fn stage_vertex(&mut self, text: &str) {
        let Some(sess) = &self.opts.session else { return };
        let v = &mut self.vertex;
        v.done += 1;
        let width = v.total.to_string().len();
        sess.step(&format!("[{}{:>width$}/{}] {}", v.label, v.done, v.total, text));
    }

    fn using_cache(&mut self) {
        match &self.opts.session {
            Some(sess) => sess.cached(),
            None => self.say(" ---> Using cache"),
        }
    }

    fn cache_get(&self, key: &str) -> Option<ImageConfig> {
        if self.opts.no_cache {
            return None;
        }
        let path = self.cache_dir.join(key);
        let cfg: ImageConfig = util::read_json(&path).ok()?;
        if cfg.rootfs.diff_ids.iter().all(|d| image::layer_dir(d).exists() && image::recover_layer_blob(d).unwrap_or(false)) {
            // The record's mtime is its last use: age and size-budget pruning
            // must see a hit as recent.
            let _ = fs::File::options().write(true).open(&path).and_then(|f| f.set_modified(std::time::SystemTime::now()));
            Some(cfg)
        } else {
            None
        }
    }

    fn cache_put(&self, key: &str, cfg: &ImageConfig) -> Result<()> {
        fs::create_dir_all(&self.cache_dir)?;
        util::write_json(&self.cache_dir.join(key), cfg)
    }

    fn cache_key(&self, parent: &ImageConfig, instr: &str, extra: &[u8]) -> Result<String> {
        let mut h = Sha256::new();
        h.update(BUILD_CACHE_SCHEMA.as_bytes());
        h.update(config_id(parent)?.as_bytes());
        h.update(instr.as_bytes());
        h.update(extra);
        Ok(hex::encode(h.finalize()))
    }

    fn base_image(&mut self, name: &str) -> Result<ImageConfig> {
        let p = self.opts.platform.clone();
        self.base_image_for(name, p.as_deref())
    }

    fn base_image_for(&mut self, name: &str, platform: Option<&str>) -> Result<ImageConfig> {
        if name == "scratch" {
            let (arch, variant) = image::parse_platform(platform);
            let mut c = ImageConfig { architecture: arch, os: "linux".into(), variant, ..Default::default() };
            c.rootfs.kind = "layers".into();
            return Ok(c);
        }
        if let Some(c) = self.named.get(name) {
            return Ok(c.clone());
        }
        if let Some(s) = self.stages.iter().find(|s| s.name.as_deref() == Some(name)) {
            return Ok(s.config.clone());
        }
        let pull = if self.opts.pull { "always" } else { "missing" };
        let mut sink: Box<dyn Write> = if self.opts.quiet { Box::new(std::io::sink()) } else { Box::new(std::io::stdout()) };
        let id = ops::ensure_image(name, pull, platform, &mut sink)?;
        let img = image::load(&id)?.with_ref(name);
        let r = Reference::parse(name)?;
        let uri = format!("pkg:docker/{}@{}?platform={}", r.familiar_name(), r.tag.clone().or(r.digest.clone()).unwrap_or_else(|| "latest".into()), image::platform_string(&img.config).replace('/', "%2F"));
        let digest = img.display_id().trim_start_matches("sha256:").to_string();
        if !self.deps.iter().any(|(u, _)| *u == uri) {
            self.deps.push((uri, digest));
        }
        Ok(img.config)
    }

    fn step_mounts(&self, cfg: &ImageConfig, ins: &Instruction, vars: &HashMap<String, String>) -> Result<StepMounts> {
        use crate::container::Mount;
        let mut sm = StepMounts { mounts: vec![], env: vec![], created: vec![], _temps: vec![] };
        let layers: Vec<PathBuf> = cfg.rootfs.diff_ids.iter().rev().map(|d| image::layer_dir(d)).collect();
        let workdir = if cfg.config.working_dir.is_empty() { "/".to_string() } else { cfg.config.working_dir.clone() };
        let abs = |t: &str| if t.starts_with('/') { t.to_string() } else { format!("{}/{}", workdir.trim_end_matches('/'), t) };
        for (k, v) in &ins.flags {
            if k != "mount" {
                continue;
            }
            let kv = parse_kv_list(&expand(v, vars));
            let get = |key: &str| kv.iter().find(|(k2, _)| k2 == key || (key == "target" && (k2 == "dst" || k2 == "destination")) || (key == "source" && k2 == "src")).map(|(_, v)| v.clone());
            let kind = get("type").unwrap_or_else(|| "bind".into());
            let target = get("target");
            let readonly = |default: bool| match (get("readonly").or(get("ro")), get("rw")) {
                (Some(v), _) => v != "false",
                (_, Some(v)) => v == "false",
                _ => default,
            };
            let mut mount = |src: &Path, dst: &str, ro: bool| {
                sm.mounts.push(Mount { kind: "bind".into(), source: src.to_string_lossy().to_string(), destination: dst.to_string(), readonly: ro, ..Default::default() });
            };
            match kind.as_str() {
                "cache" => {
                    let t = abs(&target.ok_or_else(|| anyhow!("cache mount requires target"))?);
                    let cid = get("id").unwrap_or_else(|| t.clone());
                    let dir = cache_dir().join("mounts").join(hex::encode(Sha256::digest(cid.as_bytes())));
                    if !dir.exists() {
                        fs::create_dir_all(&dir)?;
                        let mode = get("mode").and_then(|m| u32::from_str_radix(&m, 8).ok()).unwrap_or(0o755);
                        fs::set_permissions(&dir, fs::Permissions::from_mode(mode))?;
                        let (uid, gid) = (get("uid").and_then(|u| u.parse().ok()).unwrap_or(0), get("gid").and_then(|g| g.parse().ok()).unwrap_or(0));
                        let c = util::cpath(&dir);
                        unsafe { libc::chown(c.as_ptr(), uid, gid) };
                    }
                    mount(&dir, &t, readonly(false));
                }
                "tmpfs" => {
                    let t = abs(&target.ok_or_else(|| anyhow!("tmpfs mount requires target"))?);
                    let opts = get("size").map(|s| vec![format!("size={}", s)]).unwrap_or_default();
                    sm.mounts.push(Mount { kind: "tmpfs".into(), destination: t, options: opts, ..Default::default() });
                }
                "bind" => {
                    let t = abs(&target.ok_or_else(|| anyhow!("bind mount requires target"))?);
                    let source = get("source").unwrap_or_else(|| ".".into());
                    let tmp = TempPath::new()?;
                    fs::create_dir_all(tmp.path())?;
                    let staged = tmp.path().join("src");
                    match get("from") {
                        Some(from) => {
                            let src_cfg = match from.parse::<usize>() {
                                Ok(i) if i < self.stages.len() => self.stages[i].config.clone(),
                                _ if self.named.contains_key(&from) => self.named[&from].clone(),
                                _ => match self.stages.iter().find(|s| s.name.as_deref() == Some(from.as_str())) {
                                    Some(s) => s.config.clone(),
                                    None => {
                                        let mut sink = std::io::sink();
                                        let id = ops::ensure_image(&from, "missing", self.opts.platform.as_deref(), &mut sink)?;
                                        image::load(&id)?.config
                                    }
                                },
                            };
                            let src_layers: Vec<PathBuf> = src_cfg.rootfs.diff_ids.iter().rev().map(|d| image::layer_dir(d)).collect();
                            merged_copy(&src_layers, Path::new(source.trim_start_matches('/').trim_start_matches("./")), &staged)?;
                        }
                        None => {
                            let rel = source.trim_start_matches("./").trim_start_matches('/').trim_end_matches('/');
                            let rel = if rel == "." { "" } else { rel };
                            self.copy_filtered(&self.ctx.join(rel), rel, &staged, &|_| false)?;
                        }
                    }
                    mount(&staged, &t, readonly(true));
                    sm._temps.push(tmp);
                }
                "secret" => {
                    let id = get("id").or_else(|| target.as_ref().and_then(|t| Path::new(t).file_name().map(|f| f.to_string_lossy().to_string()))).ok_or_else(|| anyhow!("secret mount requires id"))?;
                    let t = target.map(|t| abs(&t)).unwrap_or_else(|| format!("/run/secrets/{}", id));
                    let required = get("required").map(|r| r == "true").unwrap_or(false);
                    let spec = self.opts.secrets.iter().map(|s| parse_kv_list(s)).find(|kv| kv.iter().any(|(k, v)| k == "id" && *v == id));
                    let data = match (&self.opts.session, spec) {
                        (Some(sess), _) => sess.secret(&id)?,
                        (None, Some(kv)) => {
                            let f = |key: &str| kv.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
                            match (f("src").or(f("source")), f("env")) {
                                (Some(p), _) => Some(fs::read(&p).with_context(|| format!("secret {}: read {}", id, p))?),
                                (None, Some(e)) => std::env::var(&e).ok().map(|v| v.into_bytes()),
                                (None, None) => std::env::var(&id).ok().map(|v| v.into_bytes()),
                            }
                        }
                        (None, None) => None,
                    };
                    match data {
                        Some(d) => {
                            let tmp = TempPath::new()?;
                            fs::write(tmp.path(), d)?;
                            let mode = get("mode").and_then(|m| u32::from_str_radix(&m, 8).ok()).unwrap_or(0o400);
                            fs::set_permissions(tmp.path(), fs::Permissions::from_mode(mode))?;
                            let (uid, gid) = (get("uid").and_then(|u| u.parse().ok()).unwrap_or(0), get("gid").and_then(|g| g.parse().ok()).unwrap_or(0));
                            let c = util::cpath(tmp.path());
                            unsafe { libc::chown(c.as_ptr(), uid, gid) };
                            mount(tmp.path(), &t, true);
                            sm._temps.push(tmp);
                        }
                        None if required => bail!("secret {} not found", id),
                        None => {}
                    }
                }
                "ssh" => {
                    let sock = match &self.opts.session {
                        Some(sess) => sess.ssh_agent(&get("id").unwrap_or_else(|| "default".into()))?.map(|p| p.to_string_lossy().to_string()),
                        None => std::env::var("SSH_AUTH_SOCK").ok().filter(|_| !self.opts.ssh.is_empty()),
                    };
                    let t = target.map(|t| abs(&t)).unwrap_or_else(|| "/run/buildkit/ssh_agent.0".into());
                    match sock {
                        Some(s) => {
                            mount(Path::new(&s), &t, false);
                            sm.env.push(format!("SSH_AUTH_SOCK={}", t));
                        }
                        None if get("required").map(|r| r == "true").unwrap_or(false) => bail!("no SSH key available; pass --ssh default"),
                        None => {}
                    }
                }
                other => bail!("unsupported mount type {}", other),
            }
        }
        for m in &sm.mounts {
            if merged_lookup(&layers, Path::new(m.destination.trim_start_matches('/'))).is_none() {
                sm.created.push(m.destination.clone());
            }
        }
        Ok(sm)
    }

    fn run_step(&mut self, cfg: &ImageConfig, argv: Vec<String>, stage_args: &HashMap<String, String>, network_mode: &str, sm: &StepMounts, privileged: bool) -> Result<String> {
        let parent_id = config_id(cfg)?;
        let id = util::random_id();
        let mut env = cfg.config.env.clone().unwrap_or_default();
        env.extend(sm.env.iter().cloned());
        for (k, v) in stage_args {
            if !env.iter().any(|e| e.split('=').next() == Some(k.as_str())) {
                env.push(format!("{}={}", k, v));
            }
        }
        let spec = Spec {
            image: parent_id.clone(),
            image_id: parent_id,
            entrypoint: vec![],
            cmd: argv,
            env,
            working_dir: cfg.config.working_dir.clone(),
            user: cfg.config.user.clone(),
            hostname: id[..12].to_string(),
            network: if network_mode.is_empty() { network::DEFAULT_NETWORK.into() } else { network_mode.into() },
            log_driver: "none".into(),
            restart_policy: "no".into(),
            mounts: sm.mounts.clone(),
            privileged,
            extra_hosts: self.opts.extra_hosts.iter().map(|h| h.replacen('=', ":", 1)).collect(),
            ..Default::default()
        };
        let mut c = Container { id: id.clone(), name: format!("fast-docker-build-{}", &id[..12]), created: util::now_nanos(), spec, ..Default::default() };
        c.create()?;
        self.say(&format!(" ---> Running in {}", &id[..12]));
        let result = (|| -> Result<String> {
            let l = runtime::launch(&mut c)?;
            let mut fds: Vec<i32> = [l.stdout_r, l.stderr_r].into_iter().flatten().collect();
            let mut buf = vec![0u8; 32 * 1024];
            while !fds.is_empty() {
                let mut pfds: Vec<libc::pollfd> = fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
                if unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) } < 0 {
                    continue;
                }
                let mut done = Vec::new();
                for p in &pfds {
                    if p.revents == 0 {
                        continue;
                    }
                    match util::read_fd(p.fd, &mut buf) {
                        Ok(n) if n > 0 => {
                            if !self.opts.quiet {
                                let _ = self.out.write_all(&buf[..n]);
                                let _ = self.out.flush();
                            }
                        }
                        _ => done.push(p.fd),
                    }
                }
                fds.retain(|fd| {
                    if done.contains(fd) {
                        close(*fd);
                        false
                    } else {
                        true
                    }
                });
            }
            let code = crate::exec::reap(l.pid);
            crate::cgroup::remove(&c.id);
            network::release_all(&c);
            if code != 0 {
                bail!("The command '{}' returned a non-zero code: {}", c.command_line(), code);
            }
            for d in &sm.created {
                let p = c.upper().join(d.trim_start_matches('/'));
                if p.is_dir() && !p.is_symlink() {
                    let _ = fs::remove_dir(&p);
                } else {
                    let _ = fs::remove_file(&p);
                }
                let mut parent = p.parent().map(|x| x.to_path_buf());
                while let Some(pp) = parent {
                    if pp == c.upper() || fs::remove_dir(&pp).is_err() {
                        break;
                    }
                    parent = pp.parent().map(|x| x.to_path_buf());
                }
            }
            transfer::store_upper(&c.upper())
        })();
        let _ = crate::container::remove_dir(&c);
        result
    }

    fn context_sources(&self, srcs: &[String]) -> Result<Vec<(PathBuf, String)>> {
        let mut out = Vec::new();
        for s in srcs {
            let pat = s.trim_start_matches("./").trim_start_matches('/');
            let pat = if pat.is_empty() || pat == "." { "" } else { pat.trim_end_matches('/') };
            if pat.is_empty() {
                out.push((self.ctx.clone(), String::new()));
                continue;
            }
            if pat.contains(['*', '?', '[']) {
                let mut stack = vec![PathBuf::new()];
                while let Some(rel) = stack.pop() {
                    for e in fs::read_dir(self.ctx.join(&rel))?.flatten() {
                        let r = rel.join(e.file_name());
                        let rs = r.to_string_lossy().to_string();
                        if self.ignore.excluded(&rs) {
                            continue;
                        }
                        if glob_match(pat, &rs) {
                            out.push((self.ctx.join(&r), rs.clone()));
                        } else if e.path().is_dir() && pat.matches('/').count() > rs.matches('/').count() {
                            stack.push(r);
                        }
                    }
                }
                continue;
            }
            let p = self.ctx.join(pat);
            if self.ignore.excluded(pat) || fs::symlink_metadata(&p).is_err() {
                bail!("failed to compute cache key: failed to calculate checksum of ref {}::{}: \"/{}\": not found", buildkit_ref(), buildkit_ref(), pat.trim_start_matches("./").trim_start_matches('/').trim_end_matches('/'));
            }
            out.push((p, pat.to_string()));
        }
        Ok(out)
    }

    fn copy_filtered(&self, src: &Path, rel: &str, dst: &Path, skip: &dyn Fn(&str) -> bool) -> Result<()> {
        let md = fs::symlink_metadata(src)?;
        if md.is_dir() {
            fs::create_dir_all(dst)?;
            for e in fs::read_dir(src)?.flatten() {
                let r = if rel.is_empty() { e.file_name().to_string_lossy().to_string() } else { format!("{}/{}", rel, e.file_name().to_string_lossy()) };
                if self.ignore.excluded(&r) || skip(&r) {
                    continue;
                }
                self.copy_filtered(&e.path(), &r, &dst.join(e.file_name()), skip)?;
            }
            let mode = if rel.is_empty() { 0o755 } else { md.mode() & 0o7777 };
            fs::set_permissions(dst, fs::Permissions::from_mode(mode))?;
            let c = util::cpath(dst);
            unsafe { libc::lchown(c.as_ptr(), 0, 0) };
            Ok(())
        } else {
            if let Some(p) = dst.parent() {
                fs::create_dir_all(p)?;
            }
            mounts::copy_tree(src, dst)?;
            let c = util::cpath(dst);
            unsafe { libc::lchown(c.as_ptr(), 0, 0) };
            Ok(())
        }
    }

    fn plan(&self, pending: &[Placement], stage: &Path, excluded: &dyn Fn(&str, &str) -> bool) -> Result<Option<Plan>> {
        let mut plan = Plan::new();
        for placement in pending {
            let planned = match placement {
                Placement::Context { from, rel, to } => match to.strip_prefix(stage) {
                    Ok(to) => self.plan_filtered(&mut plan, from, rel, to, &|r| excluded(rel, r))?,
                    Err(_) => Err(Conflict),
                },
                Placement::Image { layers, rel, to } => match to.strip_prefix(stage) {
                    Ok(to) => plan_merged(&mut plan, layers, rel, to)?,
                    Err(_) => Err(Conflict),
                },
                Placement::Archive { .. } => Err(Conflict),
            };
            if planned.is_err() {
                return Ok(None);
            }
        }
        Ok(Some(plan))
    }

    fn plan_filtered(&self, plan: &mut Plan, src: &Path, rel: &str, to: &Path, skip: &dyn Fn(&str) -> bool) -> Result<Result<(), Conflict>> {
        let md = fs::symlink_metadata(src)?;
        if !md.is_dir() {
            return Ok(plan.put(src, &md, to, 0, 0));
        }
        if plan.dir(to).is_err() {
            return Ok(Err(Conflict));
        }
        for e in fs::read_dir(src)?.flatten() {
            let name = e.file_name();
            let r = if rel.is_empty() { name.to_string_lossy().to_string() } else { format!("{}/{}", rel, name.to_string_lossy()) };
            if self.ignore.excluded(&r) || skip(&r) {
                continue;
            }
            if self.plan_filtered(plan, &e.path(), &r, &to.join(name), skip)?.is_err() {
                return Ok(Err(Conflict));
            }
        }
        Ok(plan.set_dir(to, if rel.is_empty() { 0o755 } else { md.mode() }, 0, 0))
    }

    fn place(&self, pending: &mut Vec<Placement>, excluded: &dyn Fn(&str, &str) -> bool) -> Result<()> {
        for placement in pending.drain(..) {
            match placement {
                Placement::Context { from, rel, to } => self.copy_filtered(&from, &rel, &to, &|r| excluded(&rel, r))?,
                Placement::Image { layers, rel, to } => {
                    if let Some(parent) = to.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    merged_copy(&layers, &rel, &to)?;
                }
                Placement::Archive { from, kind, to } => {
                    fs::create_dir_all(&to)?;
                    let f = fs::File::open(&from)?;
                    let r: Box<dyn Read> = match kind {
                        "gzip" => Box::new(flate2::read::MultiGzDecoder::new(f)),
                        "zstd" => Box::new(zstd::stream::read::Decoder::new(f)?),
                        _ => Box::new(f),
                    };
                    image::unpack_tar(r, &to)?;
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn copy_step(&mut self, cfg: &ImageConfig, ins: &Instruction, args: &[String], is_add: bool, vars: &HashMap<String, String>) -> Result<ImageConfig> {
        let flag = |k: &str| ins.flags.iter().find(|(fk, _)| fk == k).map(|(_, v)| expand(v, vars));
        let from = flag("from");
        let chown = flag("chown");
        let chmod = flag("chmod");
        let parents = flag("parents").is_some_and(|v| v != "false");
        let excludes: Vec<String> = ins.flags.iter().filter(|(k, _)| k == "exclude").map(|(_, v)| expand(v, vars)).collect();
        if args.len() < 2 && ins.heredocs.is_empty() {
            bail!("{} requires at least two arguments", ins.cmd);
        }
        let dest_raw = args.last().cloned().unwrap_or_default();
        let srcs = &args[..args.len() - 1];
        let workdir = if cfg.config.working_dir.is_empty() { "/".to_string() } else { cfg.config.working_dir.clone() };
        let dest = if dest_raw.starts_with('/') { dest_raw.clone() } else { format!("{}/{}", workdir.trim_end_matches('/'), dest_raw) };
        let dest = dest.split('/').filter(|part| *part != ".").collect::<Vec<_>>().join("/");
        let dest_is_dir = dest_raw.ends_with('/') || dest_raw == "." || dest_raw.ends_with("/.") || srcs.len() > 1;
        let stage = TempPath::new()?;
        fs::create_dir_all(stage.path())?;
        let mut h = Sha256::new();
        let base_layers: Vec<PathBuf> = cfg.rootfs.diff_ids.iter().rev().map(|d| image::layer_dir(d)).collect();
        let target_in = |rel_name: &str| -> PathBuf {
            let d = dest.trim_start_matches('/');
            if dest_is_dir || rel_name.is_empty() {
                stage.path().join(d).join(rel_name)
            } else {
                stage.path().join(d)
            }
        };
        let excluded = |rel: &str, r: &str| {
            let within = r.strip_prefix(rel).map(|x| x.trim_start_matches('/')).filter(|x| !x.is_empty()).unwrap_or(r);
            excludes.iter().any(|pat| glob_match(pat.trim_start_matches("./"), within) || glob_match(pat.trim_start_matches("./"), r))
        };
        let mut pending: Vec<Placement> = Vec::new();
        let mut staged = !ins.heredocs.is_empty();
        if !ins.heredocs.is_empty() {
            for (tag, body) in &ins.heredocs {
                let t = if dest_is_dir { target_in(tag) } else { target_in("") };
                fs::create_dir_all(t.parent().unwrap())?;
                fs::write(&t, body)?;
                h.update(body.as_bytes());
            }
        } else if let Some(from) = &from {
            let src_cfg = match from.parse::<usize>() {
                Ok(i) if i < self.stages.len() => self.stages[i].config.clone(),
                _ => self.base_image(from)?,
            };
            let layers: Vec<PathBuf> = src_cfg.rootfs.diff_ids.iter().rev().map(|d| image::layer_dir(d)).collect();
            h.update(src_cfg.rootfs.diff_ids.join(",").as_bytes());
            for s in srcs {
                let rel = s.trim_start_matches('/');
                let (_, md) = merged_lookup(&layers, Path::new(rel)).ok_or_else(|| anyhow!("COPY failed: stat {}: file does not exist", s))?;
                let name = Path::new(rel).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                let t = if md.is_dir() { target_in("") } else { target_in(&name) };
                pending.push(Placement::Image { layers: layers.clone(), rel: PathBuf::from(rel), to: t });
                h.update(rel.as_bytes());
            }
        } else {
            for s in srcs {
                if is_add && (s.starts_with("http://") || s.starts_with("https://")) {
                    self.place(&mut pending, &excluded)?;
                    staged = true;
                    let resp = ureq::get(s).call().with_context(|| format!("ADD {}", s))?;
                    let name = s.rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or("index.html").to_string();
                    let t = target_in(&name);
                    fs::create_dir_all(t.parent().unwrap())?;
                    let mut body = resp.into_reader();
                    let mut file = fs::File::create(&t)?;
                    let mut buf = vec![0u8; 1 << 16];
                    loop {
                        let n = body.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        h.update(&buf[..n]);
                        file.write_all(&buf[..n])?;
                    }
                    fs::set_permissions(&t, fs::Permissions::from_mode(0o600))?;
                    continue;
                }
                for (p, rel) in self.context_sources(std::slice::from_ref(s))? {
                    if !rel.is_empty() && excluded(&rel, &rel) {
                        continue;
                    }
                    let md = fs::symlink_metadata(&p)?;
                    if is_add && md.is_file() {
                        if let Some(kind) = is_archive(&p) {
                            hash_path(&mut h, &p, &rel)?;
                            let dir = stage.path().join(dest.trim_start_matches('/'));
                            pending.push(Placement::Archive { from: p, kind, to: dir });
                            continue;
                        }
                    }
                    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    let t = match (parents, md.is_dir()) {
                        (true, _) => stage.path().join(dest.trim_start_matches('/')).join(&rel),
                        (false, true) => target_in(""),
                        (false, false) => target_in(&name),
                    };
                    let mut stack = vec![(p.clone(), rel.clone())];
                    while let Some((sp, sr)) = stack.pop() {
                        if !sr.is_empty() && (self.ignore.excluded(&sr) || (sr != rel && excluded(&rel, &sr))) {
                            continue;
                        }
                        hash_path(&mut h, &sp, &sr)?;
                        if fs::symlink_metadata(&sp)?.is_dir() {
                            let mut es: Vec<_> = fs::read_dir(&sp)?.flatten().collect();
                            es.sort_by_key(|e| e.file_name());
                            for e in es {
                                let r = if sr.is_empty() { e.file_name().to_string_lossy().to_string() } else { format!("{}/{}", sr, e.file_name().to_string_lossy()) };
                                stack.push((e.path(), r));
                            }
                        }
                    }
                    pending.push(Placement::Context { from: p, rel, to: t });
                }
            }
        }
        let owner = match &chown {
            Some(o) => {
                h.update(o.as_bytes());
                Some(resolve_chown(o, &base_layers)?)
            }
            None => None,
        };
        let mode = match &chmod {
            Some(m) => {
                h.update(m.as_bytes());
                Some(u32::from_str_radix(m, 8).with_context(|| format!("invalid --chmod {}", m))?)
            }
            None => None,
        };
        let key = self.cache_key(cfg, &ins.original, &h.finalize())?;
        if let Some(c) = self.cache_get(&key) {
            self.using_cache();
            return Ok(c);
        }
        let planned = !staged && !(owner.is_some() && crate::rootless::active());
        let plan = if planned { self.plan(&pending, stage.path(), &excluded)? } else { None };
        let plan = plan.and_then(|mut plan| plan.change(Path::new(dest.trim_start_matches('/')), owner, mode).ok().map(|()| plan));
        let diff_id = match plan {
            Some(plan) => image::new_layer(Source::Tree(Box::new(|out| plan.write_tar(out))))?,
            None => {
                self.place(&mut pending, &excluded)?;
                let top = stage.path().join(dest.trim_start_matches('/'));
                if let Some((uid, gid)) = owner {
                    chown_tree(&top, uid, gid);
                }
                if let Some(mode) = mode {
                    chmod_tree(&top, mode);
                }
                transfer::store_tree(stage.path())?
            }
        };
        let mut next = cfg.clone();
        next.rootfs.diff_ids.push(diff_id);
        next.history.push(History {
            created: Some(util::rfc3339(util::now_nanos())),
            created_by: Some(format!("{} {}", ins.cmd, ins.args)),
            comment: Some("buildkit.dockerfile.v0".into()),
            empty_layer: false,
        });
        self.cache_put(&key, &next)?;
        Ok(next)
    }

    fn build(&mut self, instrs: &[Instruction]) -> Result<ImageConfig> {
        let mut global_args: HashMap<String, String> = platform_args(self.opts.platform.as_deref());
        let total = instrs.len();
        let mut cur: Option<(ImageConfig, HashMap<String, String>, Option<String>)> = None;
        let mut instrs = instrs.to_vec();
        let mut n = 0;
        while n < instrs.len() {
            let ins = &instrs[n].clone();
            let vars = match &cur {
                Some((cfg, args, _)) => {
                    let mut v = env_map(cfg);
                    v.extend(args.clone());
                    v
                }
                None => HashMap::new(),
            };
            self.step(n + 1, total, ins, &vars);
            match ins.cmd.as_str() {
                "FROM" => {
                    if let Some((cfg, _, name)) = cur.take() {
                        let done = self.opts.target.is_some() && self.opts.target == name;
                        self.stages.push(Stage { name, config: cfg });
                        if done {
                            return Ok(self.stages.last().unwrap().config.clone());
                        }
                    }
                    let words = split_words(&expand(&ins.args, &global_args));
                    let base = words.first().cloned().ok_or_else(|| anyhow!("FROM requires one argument"))?;
                    let name = if words.len() >= 3 && words[1].eq_ignore_ascii_case("as") { Some(words[2].to_lowercase()) } else { None };
                    let plat = ins.flags.iter().find(|(k, _)| k == "platform").map(|(_, v)| expand(v, &global_args)).or_else(|| self.opts.platform.clone());
                    let from_image = base != "scratch" && !self.named.contains_key(&base) && !self.stages.iter().any(|s| s.name.as_deref() == Some(base.as_str()));
                    let stage_count = instrs.iter().filter(|i| i.cmd == "FROM").count();
                    self.vertex = StageSteps {
                        label: if stage_count > 1 { format!("{} ", name.clone().unwrap_or_else(|| format!("stage-{}", self.stages.len()))) } else { String::new() },
                        done: 0,
                        total: instrs[n + 1..].iter().take_while(|i| i.cmd != "FROM").filter(|i| is_fs_step(&i.cmd)).count() + from_image as usize,
                    };
                    let shown = Reference::parse(&base).ok().filter(|_| from_image && self.opts.session.is_some());
                    if let (Some(sess), Some(r)) = (&self.opts.session, &shown) {
                        sess.step(&format!("[internal] load metadata for {}", r.full_string()));
                    }
                    let cfg = self.base_image_for(&base, plat.as_deref())?;
                    if let Some(r) = &shown {
                        let pinned = image::resolve_platform(&base, plat.as_deref())
                            .ok()
                            .flatten()
                            .and_then(|id| image::load(&id).ok())
                            .and_then(|img| img.meta.repo_digests.iter().find_map(|d| d.strip_prefix(&format!("{}@", r.familiar_name())).map(str::to_string)));
                        let text = match &pinned {
                            Some(d) => format!("FROM {}@{}", r.full_string(), d),
                            None => format!("FROM {}", r.full_string()),
                        };
                        self.stage_vertex(&text);
                        if let Some(sess) = &self.opts.session {
                            if let Some(d) = &pinned {
                                sess.completed_status(&format!("resolve {}@{}", r.full_string(), d));
                            }
                            let first_fs_step = instrs[n + 1..].iter().take_while(|i| i.cmd != "FROM").find(|i| is_fs_step(&i.cmd));
                            if first_fs_step.is_none_or(|i| i.cmd != "WORKDIR") {
                                sess.cached();
                            }
                        }
                    }
                    if let Ok(id) = config_id(&cfg) {
                        self.say(&format!(" ---> {}", short(&id)));
                    }
                    let mut cfg = cfg;
                    let triggers = cfg.config.extra.remove("OnBuild").and_then(|v| v.as_array().cloned()).unwrap_or_default();
                    let src: String = triggers.iter().filter_map(|t| t.as_str()).map(|t| format!("{}\n", t)).collect();
                    let parsed = parse_dockerfile(&src)?;
                    self.vertex.total += parsed.iter().filter(|i| is_fs_step(&i.cmd)).count();
                    instrs.splice(n + 1..n + 1, parsed);
                    cur = Some((cfg, HashMap::new(), name));
                }
                "ARG" => {
                    for w in split_words(&ins.args) {
                        let (k, default) = match w.split_once('=') {
                            Some((k, v)) => (k.to_string(), Some(v.to_string())),
                            None => (w.clone(), None),
                        };
                        let v = self.build_args.get(&k).cloned().or(default.clone());
                        match &mut cur {
                            Some((cfg, args, _)) => {
                                let mut vars = env_map(cfg);
                                vars.extend(args.clone());
                                let v = v.or_else(|| global_args.get(&k).cloned()).map(|x| expand(&x, &vars)).unwrap_or_default();
                                args.insert(k, v);
                            }
                            None => {
                                if let Some(v) = v {
                                    global_args.insert(k, expand(&v, &global_args));
                                } else {
                                    global_args.insert(k, String::new());
                                }
                            }
                        }
                    }
                }
                "RUN" => {
                    let (cfg, args, _) = cur.as_mut().ok_or_else(|| anyhow!("no build stage in current context"))?;
                    let shell = default_shell(cfg);
                    let argv = if let Some((_, body)) = ins.heredocs.first() {
                        let mut v = shell.clone();
                        v.push(body.clone());
                        v
                    } else {
                        json_or_shell(&ins.args, &shell).0
                    };
                    let net = ins.flags.iter().find(|(k, _)| k == "network").map(|(_, v)| match v.as_str() {
                        "none" => "none".to_string(),
                        "host" => "host".to_string(),
                        _ => String::new(),
                    });
                    let arg_desc: Vec<String> = {
                        let mut a: Vec<_> = args.iter().map(|(k, v)| format!("{}={}", k, v)).collect();
                        a.sort();
                        a
                    };
                    let mount_flags: Vec<String> = ins.flags.iter().filter(|(k, _)| k == "mount" || k == "security" || k == "network").map(|(k, v)| format!("{}={}", k, v)).collect();
                    let key = self.cache_key(cfg, &format!("RUN {:?} {:?} {:?}", argv, arg_desc, mount_flags), &[])?;
                    if let Some(c) = self.cache_get(&key) {
                        self.using_cache();
                        *cfg = c;
                    } else {
                        let a = args.clone();
                        let mut vars = env_map(cfg);
                        vars.extend(a.clone());
                        let cfg_snapshot = cfg.clone();
                        let sm = self.step_mounts(&cfg_snapshot, ins, &vars)?;
                        let privileged = ins.flags.iter().any(|(k, v)| k == "security" && v == "insecure");
                        let diff_id = self.run_step(&cfg_snapshot, argv.clone(), &a, net.as_deref().unwrap_or(""), &sm, privileged)?;
                        let mut next = cfg.clone();
                        next.rootfs.diff_ids.push(diff_id);
                        let created_by = if arg_desc.is_empty() { format!("RUN {}", ins.args) } else { format!("RUN |{} {} {}", arg_desc.len(), arg_desc.join(" "), ins.args) };
                        next.history.push(History { created: Some(util::rfc3339(util::now_nanos())), created_by: Some(created_by), comment: Some("buildkit.dockerfile.v0".into()), empty_layer: false });
                        self.cache_put(&key, &next)?;
                        *cfg = next;
                    }
                    let id = config_id(cfg)?;
                    self.say(&format!(" ---> {}", short(&id)));
                }
                "COPY" | "ADD" => {
                    let (cfg, args, _) = cur.clone().ok_or_else(|| anyhow!("no build stage in current context"))?;
                    let mut vars = env_map(&cfg);
                    vars.extend(args.clone());
                    let t = ins.args.trim();
                    let words: Vec<String> = if t.starts_with('[') {
                        serde_json::from_str::<Vec<String>>(t).unwrap_or_default().iter().map(|w| expand(w, &vars)).collect()
                    } else {
                        split_words(t).iter().filter(|w| !w.starts_with("<<")).map(|w| expand(w, &vars)).collect()
                    };
                    let next = self.copy_step(&cfg, ins, &words, ins.cmd == "ADD", &vars)?;
                    let id = config_id(&next)?;
                    self.say(&format!(" ---> {}", short(&id)));
                    if let Some(c) = cur.as_mut() {
                        c.0 = next;
                    }
                }
                other => {
                    let (cfg, args, _) = cur.as_mut().ok_or_else(|| anyhow!("no build stage in current context"))?;
                    let mut vars = env_map(cfg);
                    vars.extend(args.clone());
                    if !apply_config_instruction(cfg, other, &ins.args, &vars)? {
                        bail!("unknown instruction: {}", other);
                    }
                    if other == "WORKDIR" {
                        let wd = cfg.config.working_dir.clone();
                        let layers: Vec<PathBuf> = cfg.rootfs.diff_ids.iter().rev().map(|d| image::layer_dir(d)).collect();
                        if merged_lookup(&layers, Path::new(wd.trim_start_matches('/'))).is_none() {
                            let key = self.cache_key(cfg, &format!("WORKDIR {}", wd), &[])?;
                            let next = match self.cache_get(&key) {
                                Some(c) => c,
                                None => {
                                    let stage = TempPath::new()?;
                                    fs::create_dir_all(stage.path().join(wd.trim_start_matches('/')))?;
                                    let diff_id = transfer::store_tree(stage.path())?;
                                    let mut n = cfg.clone();
                                    n.rootfs.diff_ids.push(diff_id);
                                    n.history.push(History { created: Some(util::rfc3339(util::now_nanos())), created_by: Some(format!("WORKDIR {}", wd)), comment: Some("buildkit.dockerfile.v0".into()), empty_layer: false });
                                    self.cache_put(&key, &n)?;
                                    n
                                }
                            };
                            *cfg = next;
                        } else {
                            cfg.history.push(History { created: Some(util::rfc3339(util::now_nanos())), created_by: Some(format!("WORKDIR {}", wd)), comment: Some("buildkit.dockerfile.v0".into()), empty_layer: true });
                        }
                    } else {
                        cfg.history.push(History { created: Some(util::rfc3339(util::now_nanos())), created_by: Some(format!("{} {}", other, ins.args)), comment: Some("buildkit.dockerfile.v0".into()), empty_layer: true });
                    }
                    let id = config_id(cfg)?;
                    self.say(&format!(" ---> {}", short(&id)));
                }
            }
            n += 1;
        }
        let (cfg, args, name) = cur.ok_or_else(|| anyhow!("Dockerfile has no FROM instruction"))?;
        if let Some(t) = &self.opts.target {
            if name.as_deref() != Some(t.as_str()) {
                bail!("target stage \"{}\" could not be found", t);
            }
        }
        let _ = args;
        Ok(cfg)
    }
}

pub fn build(opts: &BuildOpts) -> Result<String> {
    build_with_output(opts, Box::new(std::io::stdout()))
}

pub fn build_with_output<'a>(opts: &'a BuildOpts, out: Box<dyn Write + 'a>) -> Result<String> {
    let started = util::now_nanos();
    image::init_dirs()?;
    let (ctx, dockerfile_text, df_name) = if opts.context == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        let empty = TempPath::new()?;
        fs::create_dir_all(empty.path())?;
        let p = empty.path().to_path_buf();
        std::mem::forget(empty);
        (p, s, "Dockerfile".to_string())
    } else {
        let ctx = std::path::absolute(&opts.context)?;
        if !ctx.is_dir() {
            bail!("unable to prepare context: path {:?} not found", opts.context);
        }
        let df = match &opts.dockerfile {
            Some(f) if f == "-" => {
                let mut s = String::new();
                std::io::stdin().read_to_string(&mut s)?;
                (s, "Dockerfile".to_string())
            }
            Some(f) => {
                let p = if Path::new(f).is_absolute() { PathBuf::from(f) } else if Path::new(f).exists() { std::path::absolute(f)? } else { ctx.join(f) };
                (fs::read_to_string(&p).with_context(|| format!("failed to read dockerfile: open {}", p.display()))?, p.file_name().unwrap().to_string_lossy().to_string())
            }
            None => (fs::read_to_string(ctx.join("Dockerfile")).context("failed to read dockerfile: open Dockerfile: no such file or directory")?, "Dockerfile".to_string()),
        };
        (ctx, df.0, df.1)
    };
    let instrs = parse_dockerfile(&dockerfile_text)?;
    let build_args: HashMap<String, String> = opts
        .build_args
        .iter()
        .filter_map(|a| match a.split_once('=') {
            Some((k, v)) => Some((k.to_string(), v.to_string())),
            None => std::env::var(a).ok().map(|v| (a.clone(), v)),
        })
        .collect();
    let mut b = Builder {
        opts,
        ignore: Ignore::load(&ctx, &df_name),
        ctx,
        build_args,
        stages: Vec::new(),
        out,
        cache_dir: cache_dir(),
        named: HashMap::new(),
        vertex: StageSteps::default(),
        deps: Vec::new(),
    };
    for (name, nc) in &opts.named_contexts {
        let cfg = match nc {
            NamedContext::Image(r) => b.base_image_for(r, opts.platform.as_deref())?,
            NamedContext::Dir(d) => {
                if !d.is_dir() {
                    bail!("build context {:?}: {} is not a directory", name, d.display());
                }
                let mut cfg = b.base_image_for("scratch", opts.platform.as_deref())?;
                let diff_id = transfer::store_tree(d)?;
                cfg.rootfs.diff_ids.push(diff_id);
                cfg
            }
        };
        b.named.insert(name.clone(), cfg);
    }
    let mut cfg = b.build(&instrs)?;
    if !opts.labels.is_empty() {
        let mut labels = cfg.config.labels.clone().unwrap_or_default();
        for l in &opts.labels {
            let (k, v) = l.split_once('=').unwrap_or((l, ""));
            labels.insert(k.into(), v.into());
        }
        cfg.config.labels = Some(labels);
    }
    cfg.created = cfg.history.iter().rev().find(|h| !h.empty_layer).and_then(|h| h.created.clone()).or_else(|| Some(util::rfc3339(util::now_nanos())));
    let bytes = serde_json::to_vec(&cfg)?;
    let id = image::register(&bytes, None, None)?;
    let sbom = match &opts.sbom {
        Some(scanner) => crate::sbom::scan(&id, scanner, &mut *b.out)?,
        None => Vec::new(),
    };
    let provenance = (opts.provenance.is_some() || !sbom.is_empty()).then(|| crate::transfer::Provenance {
        mode: opts.provenance.clone(),
        sbom,
        args: opts.build_args.iter().map(|a| a.split_once('=').map(|(k, v)| (format!("build-arg:{}", k), v.to_string())).unwrap_or_else(|| (format!("build-arg:{}", a), String::new()))).chain(opts.labels.iter().map(|l| l.split_once('=').map(|(k, v)| (format!("label:{}", k), v.to_string())).unwrap_or_else(|| (format!("label:{}", l), String::new())))).chain(opts.target.iter().map(|t| ("target".to_string(), t.clone()))).collect(),
        names: opts.tags.iter().chain(&opts.attest_names).cloned().collect(),
        deps: std::mem::take(&mut b.deps),
        dockerfile: Path::new(&df_name).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| "Dockerfile".into()),
        started,
    });
    let shown = crate::transfer::seal_built_image(&id, provenance.as_ref())?;
    for t in &opts.tags {
        image::tag(&id, t)?;
    }
    b.say(&format!("Successfully built {}", short(&shown)));
    for t in &opts.tags {
        let r = Reference::parse(t)?;
        b.say(&format!("Successfully tagged {}", r.familiar_string()));
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_basic() {
        let df = "# escape=\\\nFROM alpine AS base\nRUN echo a \\\n  && echo b\n# comment\nENV A=1 B=\"two words\"\nCMD [\"sh\"]\nRUN <<EOF\necho heredoc\nEOF\nCOPY --chown=1:1 a b /dst/\n";
        let ins = parse_dockerfile(df).unwrap();
        assert_eq!(ins.len(), 6);
        assert_eq!(ins[1].args, "echo a   && echo b");
        assert_eq!(ins[4].heredocs[0].1, "echo heredoc\n");
        assert_eq!(ins[5].flags, vec![("chown".to_string(), "1:1".to_string())]);
        let mut cfg = ImageConfig::default();
        apply_config_instruction(&mut cfg, "ENV", &ins[2].args, &HashMap::new()).unwrap();
        assert_eq!(cfg.config.env.unwrap(), vec!["A=1", "B=two words"]);
    }

    #[test]
    fn expansion() {
        let mut v = HashMap::new();
        v.insert("A".to_string(), "x".to_string());
        assert_eq!(expand("$A/${A}/${B:-def}/${A:+alt}/\\$A", &v), "x/x/def/alt/$A");
    }

    #[test]
    fn globbing() {
        assert!(glob_match("*.md", "README.md"));
        assert!(!glob_match("*.md", "docs/README.md"));
        assert!(glob_match("**/*.md", "docs/README.md"));
        assert!(glob_match("target", "target"));
        let ig = Ignore { patterns: vec![(false, "target".into()), (false, "*.log".into()), (true, "keep.log".into())] };
        assert!(ig.excluded("target/release/x"));
        assert!(ig.excluded("a.log"));
        assert!(!ig.excluded("keep.log"));
        assert!(!ig.excluded("src/main.rs"));
    }

    #[test]
    fn cache_prune_filters() {
        let rec = |id: &str, desc: &str| json!({"ID": id, "Type": "regular", "Description": desc, "LastUsedAt": "2026-01-01T00:00:00Z"});
        let f = |args: &[&str]| CachePrune::from_filters(&crate::filters::Filters::from_cli(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>()).unwrap(), 0);
        let r = rec("abc123", "RUN apk add curl");
        assert!(f(&[]).unwrap().matches(&r));
        assert!(f(&["id=abc"]).unwrap().matches(&r));
        assert!(!f(&["id=bcd"]).unwrap().matches(&r));
        assert!(f(&["description=apk"]).unwrap().matches(&r));
        assert!(!f(&["type=internal"]).unwrap().matches(&r));
        assert!(f(&["until=2026-06-01T00:00:00Z"]).unwrap().matches(&r));
        assert!(!f(&["until=2025-06-01T00:00:00Z"]).unwrap().matches(&r));
        // No fast-docker record is in use, shared or has a parent.
        assert!(!f(&["inuse=true"]).unwrap().matches(&r));
        assert!(f(&["inuse=false"]).unwrap().matches(&r));
        assert!(!f(&["parent=x"]).unwrap().matches(&r));
        assert_eq!(f(&["bogus=1"]).unwrap_err().to_string(), "invalid filter 'bogus'");
        assert!(f(&["until=soon"]).is_err());
    }
}

#[cfg(test)]
mod copy_tests {
    use super::*;
    use proptest::prelude::*;

    #[derive(Debug, Clone)]
    struct Made {
        path: String,
        kind: u8,
        mode: u32,
        owner: u32,
    }

    fn made() -> impl Strategy<Value = Made> {
        let path = proptest::collection::vec("[abc]", 1..4).prop_map(|p| p.join("/"));
        let mode = prop_oneof![Just(0o644u32), Just(0o4755), Just(0o2750), Just(0o2640), Just(0o1777)];
        (path, 0u8..5, mode, 0u32..3).prop_map(|(path, kind, mode, owner)| Made { path, kind, mode, owner })
    }

    fn create(root: &Path, made: &[Made]) {
        fs::create_dir_all(root).unwrap();
        for m in made {
            let path = root.join(&m.path);
            if fs::create_dir_all(path.parent().unwrap()).is_err() || fs::symlink_metadata(&path).is_ok() {
                continue;
            }
            match m.kind {
                0 => fs::create_dir(&path).unwrap(),
                1 => std::os::unix::fs::symlink("b/none", &path).unwrap(),
                2 => assert_eq!(unsafe { libc::mkfifo(util::cpath(&path).as_ptr(), 0o600) }, 0),
                _ => fs::write(&path, m.path.repeat(m.owner as usize * 40)).unwrap(),
            }
            std::os::unix::fs::lchown(&path, Some(m.owner), Some(m.owner + 5)).unwrap();
            if m.kind != 1 {
                fs::set_permissions(&path, fs::Permissions::from_mode(m.mode)).unwrap();
            }
        }
    }

    type Row = (Vec<u8>, tar::EntryType, u32, u64, u64, Option<Vec<u8>>, Vec<u8>);

    fn rows(archive: &[u8]) -> Vec<Row> {
        let mut rows = Vec::new();
        for e in tar::Archive::new(archive).entries().unwrap() {
            let mut e = e.unwrap();
            let mut data = Vec::new();
            e.read_to_end(&mut data).unwrap();
            let h = e.header();
            rows.push((e.path_bytes().into_owned(), h.entry_type(), h.mode().unwrap(), h.uid().unwrap(), h.gid().unwrap(), e.link_name_bytes().map(|l| l.into_owned()), data));
        }
        rows
    }

    fn options() -> BuildOpts {
        BuildOpts {
            tags: vec![], attest_names: vec![], provenance: None, sbom: None, dockerfile: None, build_args: vec![], no_cache: false, quiet: true,
            target: None, labels: vec![], platform: None, pull: false, context: String::new(), secrets: vec![], ssh: vec![], session: None,
            named_contexts: vec![], extra_hosts: vec![],
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 384, ..ProptestConfig::default() })]

        #[test]
        fn a_planned_copy_archives_what_a_staged_copy_does(
            context in proptest::collection::vec(made(), 1..12),
            layers in proptest::collection::vec(proptest::collection::vec(made(), 0..6), 1..3),
            copies in proptest::collection::vec((any::<bool>(), "[abc.]", "(app|app/a|\\./app/b)"), 1..4),
            ignored in "[abc](/[abc])?",
            skipped in "[abc]",
            owner in proptest::option::of((0u32..4, 0u32..4)),
            mode in proptest::option::of(prop_oneof![Just(0o700u32), Just(0o4755)]),
        ) {
            let root = std::env::temp_dir().join(format!("fast-docker-copy-{}", util::random_id()));
            create(&root.join("context"), &context);
            let layers: Vec<PathBuf> = layers.iter().enumerate().map(|(i, made)| {
                let dir = root.join(format!("layer{}", i));
                create(&dir, made);
                dir
            }).collect();
            let opts = options();
            let builder = Builder {
                opts: &opts, ignore: Ignore::parse([ignored.as_str()].into_iter()), ctx: root.join("context"), build_args: HashMap::new(),
                stages: vec![], out: Box::new(std::io::sink()), cache_dir: root.join("cache"), named: HashMap::new(),
                vertex: StageSteps::default(), deps: vec![],
            };
            let excluded = |_: &str, r: &str| r.ends_with(&skipped);
            let stage = root.join("stage");
            fs::create_dir_all(&stage).unwrap();
            let mut pending = Vec::new();
            for (from_image, source, to) in &copies {
                let rel = source.trim_matches('.');
                let to = stage.join(to);
                if *from_image && merged_lookup(&layers, Path::new(rel)).is_some() {
                    pending.push(Placement::Image { layers: layers.clone(), rel: rel.into(), to });
                } else if !*from_image && builder.ctx.join(rel).symlink_metadata().is_ok() {
                    pending.push(Placement::Context { from: builder.ctx.join(rel), rel: rel.into(), to });
                }
            }
            let planned = builder.plan(&pending, &stage, &excluded).unwrap()
                .and_then(|mut p| p.change(Path::new("app"), owner, mode).ok().map(|()| p));
            let placed = builder.place(&mut pending, &excluded);
            if let Some(plan) = planned {
                placed.unwrap();
                if let Some((uid, gid)) = owner {
                    chown_tree(&stage.join("app"), uid, gid);
                }
                if let Some(mode) = mode {
                    chmod_tree(&stage.join("app"), mode);
                }
                let mut archive = Vec::new();
                plan.write_tar(&mut archive).unwrap();
                let staged = transfer::write_tree_tar(&stage, Vec::new(), false).unwrap();
                prop_assert_eq!(rows(&archive), rows(&staged));
            }
            fs::remove_dir_all(&root).unwrap();
        }
    }
}

#[cfg(test)]
#[path = "bug_pbt/build_g6a.rs"]
mod bug_pbt_g6a;
