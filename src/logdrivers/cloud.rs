use super::{go_parse_bool, trim_newline, Sink};
use crate::container::Container;
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Event {
    stream: usize,
    line: Vec<u8>,
    time: i128,
}

struct Batcher {
    tx: Option<mpsc::Sender<Event>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Batcher {
    fn spawn(interval: Duration, max_batch: usize, mut flush: impl FnMut(Vec<Event>) + Send + 'static) -> Batcher {
        let (tx, rx) = mpsc::channel::<Event>();
        let worker = std::thread::spawn(move || {
            let mut batch = Vec::new();
            let mut deadline = Instant::now() + interval;
            loop {
                match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(e) => {
                        batch.push(e);
                        if batch.len() >= max_batch {
                            flush(std::mem::take(&mut batch));
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if !batch.is_empty() {
                            flush(std::mem::take(&mut batch));
                        }
                        deadline = Instant::now() + interval;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        if !batch.is_empty() {
                            flush(batch);
                        }
                        return;
                    }
                }
            }
        });
        Batcher { tx: Some(tx), worker: Some(worker) }
    }

    fn push(&self, stream: usize, line: &[u8], time: i128) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Event { stream, line: trim_newline(line).to_vec(), time });
        }
    }
}

impl Drop for Batcher {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

fn agent(tls: Option<Arc<rustls::ClientConfig>>) -> ureq::Agent {
    let b = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(10)).timeout(Duration::from_secs(30)).user_agent("fdock/0.1");
    match tls {
        Some(t) => b.tls_config(t).build(),
        None => b.build(),
    }
}

fn host_port(url: &str) -> String {
    let rest = url.split_once("://").map(|x| x.1).unwrap_or(url);
    let host = rest.split('/').next().unwrap_or(rest);
    if host.contains(':') {
        host.to_string()
    } else if url.starts_with("https://") {
        format!("{}:443", host)
    } else {
        format!("{}:80", host)
    }
}

fn go_http_error(method: &str, url: &str, e: &ureq::Error) -> String {
    if let ureq::Error::Transport(t) = e {
        let refused = std::error::Error::source(t)
            .and_then(|s| s.downcast_ref::<std::io::Error>())
            .is_some_and(|io| io.kind() == std::io::ErrorKind::ConnectionRefused);
        if refused {
            return format!("{} \"{}\": dial tcp {}: connect: connection refused", method, url, host_port(url));
        }
    }
    format!("{} \"{}\": {}", method, url, e)
}

fn extra_attrs(c: &Container, opts: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let keys = |k: &str| opts.get(k).map(|v| v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect::<Vec<_>>()).unwrap_or_default();
    let regex = |k: &str| opts.get(k).and_then(|v| regex::Regex::new(v).ok());
    let labels = keys("labels");
    let label_re = regex("labels-regex");
    for (k, v) in &c.spec.labels {
        if labels.contains(k) || label_re.as_ref().is_some_and(|r| r.is_match(k)) {
            out.insert(k.clone(), v.clone());
        }
    }
    let envs = keys("env");
    let env_re = regex("env-regex");
    for e in &c.spec.env {
        let (k, v) = e.split_once('=').unwrap_or((e, ""));
        if envs.iter().any(|x| x == k) || env_re.as_ref().is_some_and(|r| r.is_match(k)) {
            out.insert(k.to_string(), v.to_string());
        }
    }
    out
}

fn go_io_error(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => "no such file or directory".into(),
        std::io::ErrorKind::PermissionDenied => "permission denied".into(),
        _ => e.to_string(),
    }
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_string()
}

fn source(stream: usize) -> &'static str {
    if stream == 0 {
        "stdout"
    } else {
        "stderr"
    }
}

pub struct Splunk {
    batcher: Batcher,
}

#[derive(Clone, Copy)]
enum SplunkFormat {
    Inline,
    Json,
    Raw,
}

impl Splunk {
    pub fn open(c: &Container, opts: &BTreeMap<String, String>, tag: String) -> Result<Splunk> {
        let raw_url = opts.get("splunk-url").filter(|u| !u.is_empty()).ok_or_else(|| anyhow!("splunk: splunk-url is expected"))?;
        let (scheme, rest) = raw_url.split_once("://").ok_or_else(|| anyhow!("splunk: failed to parse {} as url value in splunk-url", raw_url))?;
        let host = rest.split('/').next().unwrap_or_default();
        let path = &rest[host.len()..];
        if !matches!(scheme, "http" | "https") || host.is_empty() || !(path.is_empty() || path == "/") {
            bail!("splunk: expected format scheme://dns_name_or_ip:port for splunk-url");
        }
        let token = opts.get("splunk-token").filter(|t| !t.is_empty()).ok_or_else(|| anyhow!("splunk: splunk-token is expected"))?.clone();
        let insecure = opts.get("splunk-insecureskipverify").map(|v| go_parse_bool(v)).transpose()?.unwrap_or(false);
        let tls = if insecure {
            Some(crate::swarm_rpc::https_insecure_config()?)
        } else if let Some(ca) = opts.get("splunk-capath") {
            let pem = std::fs::read_to_string(ca).map_err(|e| anyhow!("open {}: {}", ca, go_io_error(&e)))?;
            Some(crate::swarm_rpc::https_config(crate::swarm_ca::pem_ders(&pem))?)
        } else {
            None
        };
        let gzip = opts.get("splunk-gzip").map(|v| go_parse_bool(v)).transpose()?.unwrap_or(false);
        let level = match opts.get("splunk-gzip-level") {
            Some(v) if gzip => match v.parse::<i32>() {
                Ok(n) if (-1..=9).contains(&n) => n,
                _ => bail!("not supported level '{}' for splunk-gzip-level (supported values between -1 and 9)", v),
            },
            _ => -1,
        };
        let url = format!("{}://{}/services/collector/event/1.0", scheme, host);
        let agent = agent(tls);
        let verify = opts.get("splunk-verify-connection").map(|v| go_parse_bool(v)).transpose()?.unwrap_or(true);
        if verify {
            match agent.request("OPTIONS", &url).set("Authorization", &format!("Splunk {}", token)).call() {
                Ok(_) => {}
                Err(ureq::Error::Status(code, r)) => bail!("splunk: failed to verify connection - {} - {}", code, r.into_string().unwrap_or_default()),
                Err(e) => bail!("{}", go_http_error("Options", &url, &e)),
            }
        }
        let format = match opts.get("splunk-format").map(String::as_str).unwrap_or("inline") {
            "inline" => SplunkFormat::Inline,
            "json" => SplunkFormat::Json,
            "raw" => SplunkFormat::Raw,
            f => bail!("unknown format specified {}, supported formats are inline, json and raw", f),
        };
        let attrs = extra_attrs(c, opts);
        let mut base = Map::new();
        base.insert("host".into(), hostname().into());
        for (opt, key) in [("splunk-source", "source"), ("splunk-sourcetype", "sourcetype"), ("splunk-index", "index")] {
            if let Some(v) = opts.get(opt).filter(|v| !v.is_empty()) {
                base.insert(key.into(), v.clone().into());
            }
        }
        let batcher = Batcher::spawn(Duration::from_secs(5), 1000, move |events| {
            let mut body = Vec::new();
            for e in events {
                let mut m = base.clone();
                m.insert("event".into(), splunk_event(format, &tag, &attrs, &e));
                m.insert("time".into(), format!("{:.6}", e.time as f64 / 1e9).into());
                body.extend(serde_json::to_vec(&Value::Object(m)).unwrap_or_default());
            }
            let mut req = agent.post(&url).set("Authorization", &format!("Splunk {}", token)).set("Content-Type", "application/json");
            if gzip {
                let lvl = if level < 0 { flate2::Compression::default() } else { flate2::Compression::new(level as u32) };
                let mut enc = flate2::write::GzEncoder::new(Vec::new(), lvl);
                let _ = enc.write_all(&body);
                body = enc.finish().unwrap_or_default();
                req = req.set("Content-Encoding", "gzip");
            }
            let _ = req.send_bytes(&body);
        });
        Ok(Splunk { batcher })
    }
}

fn splunk_event(format: SplunkFormat, tag: &str, attrs: &BTreeMap<String, String>, e: &Event) -> Value {
    let text = String::from_utf8_lossy(&e.line).to_string();
    match format {
        SplunkFormat::Raw => {
            let mut prefix = String::new();
            if !tag.is_empty() {
                prefix.push_str(tag);
                prefix.push(' ');
            }
            for (k, v) in attrs {
                prefix.push_str(&format!("{}={} ", k, v));
            }
            Value::String(prefix + &text)
        }
        SplunkFormat::Inline | SplunkFormat::Json => {
            let line = match format {
                SplunkFormat::Json => serde_json::from_slice::<Value>(&e.line).unwrap_or(Value::String(text)),
                _ => Value::String(text),
            };
            let mut ev = json!({"line": line, "source": source(e.stream), "tag": tag});
            if !attrs.is_empty() {
                ev["attrs"] = json!(attrs);
            }
            ev
        }
    }
}

impl Sink for Splunk {
    fn send(&mut self, stream: usize, line: &[u8], time: i128) {
        self.batcher.push(stream, line, time);
    }
}

const IMDS: &str = "http://169.254.169.254";

fn imds_get(agent: &ureq::Agent, op: &str, path: &str, headers: &[(&str, &str)]) -> Result<String> {
    let url = format!("{}{}", IMDS, path);
    let mut last = String::new();
    for _ in 0..3 {
        let mut req = agent.get(&url);
        for (k, v) in headers {
            req = req.set(k, v);
        }
        match req.call() {
            Ok(r) => return Ok(r.into_string()?),
            Err(ureq::Error::Status(code, _)) => bail!("operation error ec2imds: {}, http response error StatusCode: {}", op, code),
            Err(e) => last = go_http_error("Get", &url, &e),
        }
    }
    bail!("operation error ec2imds: {}, exceeded maximum number of attempts, 3, request send failed, {}", op, last)
}

fn imds_agent() -> ureq::Agent {
    ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(1)).timeout(Duration::from_secs(2)).build()
}

#[derive(Clone)]
struct AwsCredentials {
    key: String,
    secret: String,
    token: Option<String>,
}

fn aws_credentials(credentials_endpoint: Option<&str>) -> Result<AwsCredentials> {
    if let (Ok(key), Ok(secret)) = (std::env::var("AWS_ACCESS_KEY_ID"), std::env::var("AWS_SECRET_ACCESS_KEY")) {
        return Ok(AwsCredentials { key, secret, token: std::env::var("AWS_SESSION_TOKEN").ok().filter(|t| !t.is_empty()) });
    }
    if let Some(path) = credentials_endpoint {
        let url = format!("http://169.254.170.2{}", path);
        let body = imds_agent().get(&url).call().map_err(|e| anyhow!("get credentials: {}", go_http_error("Get", &url, &e)))?.into_string()?;
        return aws_credentials_json(&body);
    }
    if let Some(c) = aws_shared_credentials() {
        return Ok(c);
    }
    let agent = imds_agent();
    let role = imds_get(&agent, "GetMetadata", "/latest/meta-data/iam/security-credentials/", &[])
        .map_err(|e| anyhow!("get identity: get credentials: failed to refresh cached credentials, no EC2 IMDS role found, {}", e))?;
    let role = role.lines().next().unwrap_or_default().trim().to_string();
    let body = imds_get(&agent, "GetMetadata", &format!("/latest/meta-data/iam/security-credentials/{}", role), &[])?;
    aws_credentials_json(&body)
}

fn aws_credentials_json(body: &str) -> Result<AwsCredentials> {
    let v: Value = serde_json::from_str(body)?;
    let field = |k: &str| v[k].as_str().map(String::from);
    Ok(AwsCredentials {
        key: field("AccessKeyId").ok_or_else(|| anyhow!("credentials response without AccessKeyId"))?,
        secret: field("SecretAccessKey").ok_or_else(|| anyhow!("credentials response without SecretAccessKey"))?,
        token: field("Token"),
    })
}

fn aws_shared_credentials() -> Option<AwsCredentials> {
    let path = std::env::var("AWS_SHARED_CREDENTIALS_FILE").ok().or_else(|| std::env::var("HOME").ok().map(|h| format!("{}/.aws/credentials", h)))?;
    let text = std::fs::read_to_string(path).ok()?;
    let profile = std::env::var("AWS_PROFILE").unwrap_or_else(|_| "default".into());
    let mut current = String::new();
    let mut vals: BTreeMap<String, String> = BTreeMap::new();
    for l in text.lines() {
        let l = l.trim();
        if let Some(name) = l.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
            current = name.trim().to_string();
        } else if current == profile {
            if let Some((k, v)) = l.split_once('=') {
                vals.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
    }
    Some(AwsCredentials {
        key: vals.get("aws_access_key_id")?.clone(),
        secret: vals.get("aws_secret_access_key")?.clone(),
        token: vals.get("aws_session_token").cloned(),
    })
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key), data).as_ref().to_vec()
}

struct SigningScope<'a> {
    region: &'a str,
    service: &'a str,
    amz_date: &'a str,
}

fn sigv4_authorization(creds: &AwsCredentials, scope: &SigningScope, method: &str, path: &str, headers: &BTreeMap<String, String>, body: &[u8]) -> String {
    let SigningScope { region, service, amz_date } = *scope;
    let signed: Vec<&str> = headers.keys().map(String::as_str).collect();
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{}:{}\n", k, v.trim())).collect();
    let canonical = format!("{}\n{}\n\n{}\n{}\n{}", method, path, canonical_headers, signed.join(";"), hex::encode(Sha256::digest(body)));
    let date = &amz_date[..8];
    let credential_scope = format!("{}/{}/{}/aws4_request", date, region, service);
    let to_sign = format!("AWS4-HMAC-SHA256\n{}\n{}\n{}", amz_date, credential_scope, hex::encode(Sha256::digest(canonical.as_bytes())));
    let k_date = hmac(format!("AWS4{}", creds.secret).as_bytes(), date.as_bytes());
    let k_region = hmac(&k_date, region.as_bytes());
    let k_service = hmac(&k_region, service.as_bytes());
    let k_signing = hmac(&k_service, b"aws4_request");
    let signature = hex::encode(hmac(&k_signing, to_sign.as_bytes()));
    format!("AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}", creds.key, credential_scope, signed.join(";"), signature)
}

fn amz_date(nanos: i128) -> String {
    let s = util::rfc3339(nanos);
    format!("{}{}{}T{}{}{}Z", &s[0..4], &s[5..7], &s[8..10], &s[11..13], &s[14..16], &s[17..19])
}

struct CloudWatch {
    agent: ureq::Agent,
    endpoint: String,
    region: String,
    creds: Option<AwsCredentials>,
    credentials_endpoint: Option<String>,
    emf: bool,
}

impl CloudWatch {
    fn call(&mut self, op: &str, body: &Value) -> Result<()> {
        let creds = match &self.creds {
            Some(c) => c.clone(),
            None => {
                let c = aws_credentials(self.credentials_endpoint.as_deref()).map_err(|e| anyhow!("operation error CloudWatch Logs: {}, exceeded maximum number of attempts, 3, {}", op, e))?;
                self.creds = Some(c.clone());
                c
            }
        };
        let payload = serde_json::to_vec(body)?;
        let date = amz_date(util::now_nanos());
        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_string(), "application/x-amz-json-1.1".to_string());
        headers.insert("host".to_string(), self.endpoint.split_once("://").map(|x| x.1).unwrap_or(&self.endpoint).trim_end_matches('/').to_string());
        headers.insert("x-amz-date".to_string(), date.clone());
        headers.insert("x-amz-target".to_string(), format!("Logs_20140328.{}", op));
        if let Some(t) = &creds.token {
            headers.insert("x-amz-security-token".to_string(), t.clone());
        }
        if self.emf && op == "PutLogEvents" {
            headers.insert("x-amzn-logs-format".to_string(), "json/emf".to_string());
        }
        let auth = sigv4_authorization(&creds, &SigningScope { region: &self.region, service: "logs", amz_date: &date }, "POST", "/", &headers, &payload);
        let mut req = self.agent.post(&format!("{}/", self.endpoint.trim_end_matches('/')));
        for (k, v) in headers.iter().filter(|(k, _)| k.as_str() != "host") {
            req = req.set(k, v);
        }
        match req.set("Authorization", &auth).send_bytes(&payload) {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(code, r)) => {
                let v: Value = r.into_json().unwrap_or(Value::Null);
                let kind = v["__type"].as_str().unwrap_or_default().rsplit('#').next().unwrap_or_default().to_string();
                let message = v["message"].as_str().or(v["Message"].as_str()).unwrap_or_default().to_string();
                bail!("operation error CloudWatch Logs: {}, https response error StatusCode: {}, api error {}: {}", op, code, kind, message)
            }
            Err(e) => bail!("operation error CloudWatch Logs: {}, {}", op, go_http_error("Post", &format!("{}/", self.endpoint.trim_end_matches('/')), &e)),
        }
    }

    fn create(&mut self, op: &str, body: Value) -> Result<()> {
        match self.call(op, &body) {
            Err(e) if e.to_string().contains("ResourceAlreadyExistsException") => Ok(()),
            r => r,
        }
    }
}

pub struct AwsLogs {
    batcher: Batcher,
}

const STRFTIME_REGEX: [(&str, &str); 18] = [
    ("%a", r"\b(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun)\b"),
    ("%A", r"\b(?:Monday|Tuesday|Wednesday|Thursday|Friday|Saturday|Sunday)\b"),
    ("%b", r"\b(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)\b"),
    ("%B", r"\b(?:January|February|March|April|May|June|July|August|September|October|November|December)\b"),
    ("%d", r"\b(?:0[1-9]|[1,2][0-9]|3[0,1])\b"),
    ("%f", r"(?:\d{6})"),
    ("%H", r"\b(?:[0,1][0-9]|2[0-3])\b"),
    ("%I", r"\b(?:0[0-9]|1[0-2])\b"),
    ("%j", r"\b(?:0[0-9][1-9]|[1,2][0-9][0-9]|3[0-5][0-9]|36[0-6])\b"),
    ("%L", r"\.\d{3}"),
    ("%m", r"\b(?:0[1-9]|1[0-2])\b"),
    ("%M", r"\b(?:[0-5][0-9])\b"),
    ("%p", r"\b(?:AM|PM)\b"),
    ("%S", r"\b(?:[0-5][0-9])\b"),
    ("%y", r"\b(?:\d{2})\b"),
    ("%Y", r"\b(?:\d{4})\b"),
    ("%z", r"(?:Z|[+-](?:2[0-3]|[01][0-9])(?::?(?:[0-5][0-9])))"),
    ("%Z", r"\b(?:[A-Z]{3,4})\b"),
];

fn multiline_pattern(opts: &BTreeMap<String, String>) -> Result<Option<regex::Regex>> {
    let pattern = if let Some(p) = opts.get("awslogs-multiline-pattern") {
        p.clone()
    } else if let Some(f) = opts.get("awslogs-datetime-format") {
        let mut p = f.clone();
        for (k, v) in STRFTIME_REGEX {
            p = p.replace(k, v);
        }
        p
    } else {
        return Ok(None);
    };
    regex::Regex::new(&format!("^{}", pattern)).map(Some).map_err(|e| anyhow!("awslogs could not parse multiline pattern key <nil>: error parsing regexp: {}", e))
}

const AWS_MAX_BATCH_EVENTS: usize = 10_000;
const AWS_MAX_BATCH_BYTES: usize = 1_048_576;
const AWS_EVENT_OVERHEAD: usize = 26;

impl AwsLogs {
    pub fn open(c: &Container, opts: &BTreeMap<String, String>) -> Result<AwsLogs> {
        let group = opts.get("awslogs-group").cloned().unwrap_or_default();
        let stream = opts.get("awslogs-stream").or(opts.get("tag")).filter(|s| !s.is_empty()).cloned().unwrap_or_else(|| c.id.clone());
        let region = match opts.get("awslogs-region").filter(|r| !r.is_empty()).cloned().or_else(|| std::env::var("AWS_REGION").ok().filter(|r| !r.is_empty())) {
            Some(r) => r,
            None => {
                let doc = imds_get(&imds_agent(), "GetRegion", "/latest/dynamic/instance-identity/document", &[]).map_err(|e| anyhow!("cannot determine region for awslogs driver: {}", e))?;
                serde_json::from_str::<Value>(&doc)?["region"].as_str().map(String::from).ok_or_else(|| anyhow!("cannot determine region for awslogs driver: region missing from instance identity document"))?
            }
        };
        let flag = |k: &str, default: bool| opts.get(k).map(|v| go_parse_bool(v)).transpose().map(|b| b.unwrap_or(default));
        let create_group = flag("awslogs-create-group", false)?;
        let create_stream = flag("awslogs-create-stream", true)?;
        let flush_every = opts.get("awslogs-force-flush-interval-seconds").and_then(|v| v.parse::<u64>().ok()).unwrap_or(5);
        let pattern = multiline_pattern(opts)?;
        let mut cw = CloudWatch {
            agent: agent(None),
            endpoint: opts.get("awslogs-endpoint").filter(|e| !e.is_empty()).cloned().unwrap_or_else(|| format!("https://logs.{}.amazonaws.com", region)),
            region,
            creds: None,
            credentials_endpoint: opts.get("awslogs-credentials-endpoint").cloned(),
            emf: opts.get("awslogs-format").is_some_and(|f| f == "json/emf"),
        };
        if create_group {
            cw.create("CreateLogGroup", json!({"logGroupName": group})).map_err(|e| anyhow!("failed to create Cloudwatch log group: {}", e))?;
        }
        if create_stream {
            cw.create("CreateLogStream", json!({"logGroupName": group, "logStreamName": stream})).map_err(|e| anyhow!("failed to create Cloudwatch log stream: {}", e))?;
        }
        let mut pending: Option<(i128, String)> = None;
        let batcher = Batcher::spawn(Duration::from_secs(flush_every), AWS_MAX_BATCH_EVENTS, move |events| {
            let mut messages: Vec<(i128, String)> = Vec::new();
            for e in events {
                let text = String::from_utf8_lossy(&e.line).to_string();
                match &pattern {
                    Some(re) => {
                        let starts = re.is_match(&text);
                        match &mut pending {
                            Some((_, buf)) if !starts => {
                                buf.push('\n');
                                buf.push_str(&text);
                            }
                            _ => {
                                if let Some(done) = pending.replace((e.time, text)) {
                                    messages.push(done);
                                }
                            }
                        }
                    }
                    None if !text.is_empty() => messages.push((e.time, text)),
                    None => {}
                }
            }
            if let Some(done) = pending.take() {
                messages.push(done);
            }
            messages.sort_by_key(|m| m.0);
            let mut batch: Vec<Value> = Vec::new();
            let mut bytes = 0;
            for (time, message) in messages {
                let size = message.len() + AWS_EVENT_OVERHEAD;
                if !batch.is_empty() && bytes + size > AWS_MAX_BATCH_BYTES {
                    let _ = cw.call("PutLogEvents", &json!({"logGroupName": group, "logStreamName": stream, "logEvents": std::mem::take(&mut batch)}));
                    bytes = 0;
                }
                bytes += size;
                batch.push(json!({"timestamp": (time / 1_000_000) as i64, "message": message}));
            }
            if !batch.is_empty() {
                let _ = cw.call("PutLogEvents", &json!({"logGroupName": group, "logStreamName": stream, "logEvents": batch}));
            }
        });
        Ok(AwsLogs { batcher })
    }
}

impl Sink for AwsLogs {
    fn send(&mut self, stream: usize, line: &[u8], time: i128) {
        self.batcher.push(stream, line, time);
    }
}

const GCE_METADATA: &str = "http://169.254.169.254/computeMetadata/v1";
const GCP_LOGGING_SCOPE: &str = "https://www.googleapis.com/auth/logging.write";
const GCP_ENTRIES_WRITE: &str = "https://logging.googleapis.com/v2/entries:write";

fn gce_metadata(path: &str) -> Option<String> {
    imds_agent().get(&format!("{}/{}", GCE_METADATA, path)).set("Metadata-Flavor", "Google").call().ok()?.into_string().ok()
}

enum GcpCredentials {
    ServiceAccount { email: String, key: ring::signature::RsaKeyPair, token_uri: String },
    AuthorizedUser { client_id: String, client_secret: String, refresh_token: String, token_uri: String },
    Metadata,
}

fn b64url(data: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

impl GcpCredentials {
    fn find() -> Result<GcpCredentials> {
        let path = match std::env::var("GOOGLE_APPLICATION_CREDENTIALS") {
            Ok(p) => Some(p),
            Err(_) => std::env::var("HOME").ok().map(|h| format!("{}/.config/gcloud/application_default_credentials.json", h)).filter(|p| std::path::Path::new(p).exists()),
        };
        let Some(path) = path else {
            if gce_metadata("instance/service-accounts/default/email").is_some() {
                return Ok(GcpCredentials::Metadata);
            }
            bail!("credentials: could not find default credentials. See https://cloud.google.com/docs/authentication/external/set-up-adc for more information");
        };
        let text = std::fs::read_to_string(&path).map_err(|e| anyhow!("credentials: open {}: {}", path, go_io_error(&e)))?;
        let v: Value = serde_json::from_str(&text).context("credentials: invalid credentials file")?;
        let field = |k: &str| v[k].as_str().map(String::from).ok_or_else(|| anyhow!("credentials: missing {} in {}", k, path));
        match v["type"].as_str().unwrap_or_default() {
            "service_account" => {
                let der = crate::swarm_ca::pem_der(&field("private_key")?).ok_or_else(|| anyhow!("credentials: invalid private_key"))?;
                let key = ring::signature::RsaKeyPair::from_pkcs8(&der).map_err(|_| anyhow!("credentials: invalid private_key"))?;
                Ok(GcpCredentials::ServiceAccount { email: field("client_email")?, key, token_uri: field("token_uri").unwrap_or_else(|_| "https://oauth2.googleapis.com/token".into()) })
            }
            "authorized_user" => Ok(GcpCredentials::AuthorizedUser {
                client_id: field("client_id")?,
                client_secret: field("client_secret")?,
                refresh_token: field("refresh_token")?,
                token_uri: field("token_uri").unwrap_or_else(|_| "https://oauth2.googleapis.com/token".into()),
            }),
            t => bail!("credentials: unsupported credentials type {:?}", t),
        }
    }

    fn token(&self, agent: &ureq::Agent) -> Result<(String, Instant)> {
        let response: Value = match self {
            GcpCredentials::ServiceAccount { email, key, token_uri } => {
                let now = (util::now_nanos() / 1_000_000_000) as i64;
                let header = b64url(br#"{"alg":"RS256","typ":"JWT"}"#);
                let claims = b64url(&serde_json::to_vec(&json!({"iss": email, "scope": GCP_LOGGING_SCOPE, "aud": token_uri, "iat": now, "exp": now + 3600}))?);
                let input = format!("{}.{}", header, claims);
                let mut sig = vec![0u8; key.public().modulus_len()];
                key.sign(&ring::signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), input.as_bytes(), &mut sig).map_err(|_| anyhow!("credentials: signing failed"))?;
                let assertion = format!("{}.{}", input, b64url(&sig));
                agent
                    .post(token_uri)
                    .send_form(&[("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"), ("assertion", &assertion)])
                    .map_err(|e| anyhow!("oauth2: cannot fetch token: {}", go_http_error("Post", token_uri, &e)))?
                    .into_json()?
            }
            GcpCredentials::AuthorizedUser { client_id, client_secret, refresh_token, token_uri } => agent
                .post(token_uri)
                .send_form(&[("grant_type", "refresh_token"), ("client_id", client_id), ("client_secret", client_secret), ("refresh_token", refresh_token)])
                .map_err(|e| anyhow!("oauth2: cannot fetch token: {}", go_http_error("Post", token_uri, &e)))?
                .into_json()?,
            GcpCredentials::Metadata => serde_json::from_str(&gce_metadata("instance/service-accounts/default/token").ok_or_else(|| anyhow!("compute: metadata token unavailable"))?)?,
        };
        let token = response["access_token"].as_str().ok_or_else(|| anyhow!("oauth2: server response missing access_token"))?.to_string();
        let ttl = response["expires_in"].as_u64().unwrap_or(3600).saturating_sub(60);
        Ok((token, Instant::now() + Duration::from_secs(ttl)))
    }
}

struct GcpClient {
    agent: ureq::Agent,
    creds: GcpCredentials,
    token: Option<(String, Instant)>,
}

impl GcpClient {
    fn write(&mut self, body: &Value) -> Result<()> {
        let token = match &self.token {
            Some((t, until)) if Instant::now() < *until => t.clone(),
            _ => {
                let t = self.creds.token(&self.agent)?;
                self.token = Some(t.clone());
                t.0
            }
        };
        match self.agent.post(GCP_ENTRIES_WRITE).set("Authorization", &format!("Bearer {}", token)).send_json(body) {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(code, r)) => {
                let v: Value = r.into_json().unwrap_or(Value::Null);
                bail!("rpc error: code = {} desc = {}", code, v["error"]["message"].as_str().unwrap_or_default())
            }
            Err(e) => bail!("{}", go_http_error("Post", GCP_ENTRIES_WRITE, &e)),
        }
    }
}

pub struct GcpLogs {
    batcher: Batcher,
}

impl GcpLogs {
    pub fn open(c: &Container, opts: &BTreeMap<String, String>) -> Result<GcpLogs> {
        let on_gce_cell = std::cell::OnceCell::new();
        let on_gce = || *on_gce_cell.get_or_init(|| gce_metadata("instance/id").is_some());
        let project = match opts.get("gcp-project").filter(|p| !p.is_empty()) {
            Some(p) => p.clone(),
            None => on_gce()
                .then(|| gce_metadata("project/project-id"))
                .flatten()
                .ok_or_else(|| anyhow!("No project was specified and couldn't read project from the metadata server. Please specify a project"))?,
        };
        let mut client = GcpClient { agent: agent(None), creds: GcpCredentials::find()?, token: None };
        client
            .write(&json!({"entries": [{"logName": format!("projects/{}/logs/ping", project), "resource": {"type": "global"}, "textPayload": "ping", "insertId": "ping", "timestamp": "1970-01-01T00:00:00Z"}]}))
            .map_err(|e| anyhow!("unable to connect or authenticate with Google Cloud Logging: {}", e))?;
        let meta = |opt: &str, path: &str| opts.get(opt).filter(|v| !v.is_empty()).cloned().or_else(|| on_gce().then(|| gce_metadata(path)).flatten());
        let zone = meta("gcp-meta-zone", "instance/zone").map(|z| z.rsplit('/').next().unwrap_or_default().to_string());
        let instance_name = meta("gcp-meta-name", "instance/name");
        let instance_id = meta("gcp-meta-id", "instance/id");
        let resource = match (&instance_id, &zone) {
            (Some(id), Some(z)) => json!({"type": "gce_instance", "labels": {"instance_id": id, "zone": z}}),
            _ => json!({"type": "global"}),
        };
        let mut instance = Map::new();
        for (k, v) in [("name", &instance_name), ("id", &instance_id), ("zone", &zone)] {
            if let Some(v) = v {
                instance.insert(k.into(), v.clone().into());
            }
        }
        let mut container = json!({
            "name": format!("/{}", c.name),
            "id": c.id,
            "imageName": c.spec.image,
            "imageId": c.spec.image_id,
            "created": util::rfc3339(c.created),
        });
        if opts.get("gcp-log-cmd").is_some_and(|v| v == "true") {
            let (p, a) = c.path_and_args();
            container["command"] = json!(std::iter::once(p).chain(a).collect::<Vec<_>>());
        }
        let attrs = extra_attrs(c, opts);
        if !attrs.is_empty() {
            container["metadata"] = json!(attrs);
        }
        let log_name = format!("projects/{}/logs/gcplogs-docker-driver", project);
        let batcher = Batcher::spawn(Duration::from_secs(1), 1000, move |events| {
            let entries: Vec<Value> = events
                .iter()
                .map(|e| {
                    let mut payload = json!({"container": container, "message": String::from_utf8_lossy(&e.line)});
                    if !instance.is_empty() {
                        payload["instance"] = Value::Object(instance.clone());
                    }
                    let mut entry = json!({"timestamp": util::rfc3339(e.time), "jsonPayload": payload});
                    if e.stream == 1 {
                        entry["severity"] = json!("ERROR");
                    }
                    entry
                })
                .collect();
            let _ = client.write(&json!({"logName": log_name, "resource": resource, "entries": entries}));
        });
        Ok(GcpLogs { batcher })
    }
}

impl Sink for GcpLogs {
    fn send(&mut self, stream: usize, line: &[u8], time: i128) {
        self.batcher.push(stream, line, time);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sigv4_matches_aws_get_vanilla_vector() {
        let creds = AwsCredentials { key: "AKIDEXAMPLE".into(), secret: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(), token: None };
        let mut headers = BTreeMap::new();
        headers.insert("host".to_string(), "example.amazonaws.com".to_string());
        headers.insert("x-amz-date".to_string(), "20150830T123600Z".to_string());
        let auth = sigv4_authorization(&creds, &SigningScope { region: "us-east-1", service: "service", amz_date: "20150830T123600Z" }, "GET", "/", &headers, b"");
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
    }

    #[test]
    fn datetime_format_groups_continuation_lines() {
        let mut opts = BTreeMap::new();
        opts.insert("awslogs-datetime-format".to_string(), "%Y-%m-%d".to_string());
        let re = multiline_pattern(&opts).unwrap().unwrap();
        assert!(re.is_match("2024-01-31 start"));
        assert!(!re.is_match("  at frame"));
    }
}
