use crate::container::Container;
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::io::Write;
use std::net::{TcpStream, UdpSocket};
use std::os::unix::net::UnixDatagram;

mod cloud;

pub const DRIVERS: [&str; 10] = ["awslogs", "fluentd", "gcplogs", "gelf", "journald", "json-file", "local", "none", "splunk", "syslog"];

const COMMON_OPTS: [&str; 2] = ["mode", "max-buffer-size"];
const META_OPTS: [&str; 5] = ["tag", "labels", "labels-regex", "env", "env-regex"];

fn allowed_opts(driver: &str) -> Option<Vec<&'static str>> {
    let specific: &[&str] = match driver {
        "json-file" => &["max-size", "max-file", "compress", "tag", "labels", "labels-regex", "env", "env-regex"],
        "local" => &["max-size", "max-file", "compress"],
        "none" => &[],
        "syslog" => &["syslog-address", "syslog-facility", "syslog-format", "syslog-tls-ca-cert", "syslog-tls-cert", "syslog-tls-key", "syslog-tls-skip-verify"],
        "journald" => &[],
        "gelf" => &["gelf-address", "gelf-compression-type", "gelf-compression-level", "gelf-tcp-max-reconnect", "gelf-tcp-reconnect-delay"],
        "fluentd" => &[
            "fluentd-address",
            "fluentd-async",
            "fluentd-async-connect",
            "fluentd-buffer-limit",
            "fluentd-retry-wait",
            "fluentd-max-retries",
            "fluentd-sub-second-precision",
            "fluentd-request-ack",
            "fluentd-write-timeout",
        ],
        "awslogs" => &[
            "awslogs-region",
            "awslogs-endpoint",
            "awslogs-group",
            "awslogs-create-group",
            "awslogs-create-stream",
            "awslogs-stream",
            "awslogs-datetime-format",
            "awslogs-multiline-pattern",
            "awslogs-credentials-endpoint",
            "awslogs-force-flush-interval-seconds",
            "awslogs-max-buffered-events",
            "awslogs-format",
            "tag",
        ],
        "splunk" => &[
            "splunk-url",
            "splunk-token",
            "splunk-source",
            "splunk-sourcetype",
            "splunk-index",
            "splunk-capath",
            "splunk-caname",
            "splunk-insecureskipverify",
            "splunk-format",
            "splunk-verify-connection",
            "splunk-gzip",
            "splunk-gzip-level",
        ],
        "gcplogs" => &["gcp-project", "gcp-log-cmd", "gcp-meta-zone", "gcp-meta-name", "gcp-meta-id", "labels", "labels-regex", "env", "env-regex"],
        _ => return None,
    };
    let mut all: Vec<&str> = specific.to_vec();
    all.extend(COMMON_OPTS);
    if !matches!(driver, "json-file" | "local" | "none" | "awslogs" | "gcplogs") {
        all.extend(META_OPTS);
    }
    Some(all)
}

pub fn validate(driver: &str, opts: &BTreeMap<String, String>) -> Result<()> {
    let allowed = allowed_opts(driver).ok_or_else(|| anyhow!("error looking up logging plugin {}: plugin \"{}\" not found", driver, driver))?;
    if let Some(k) = opts.keys().find(|k| !allowed.contains(&k.as_str())) {
        if driver == "gcplogs" {
            bail!("{:?} is not a valid option for the gcplogs driver", k);
        }
        bail!("unknown log opt '{}' for {} log driver", k, driver);
    }
    if driver == "gelf" && !opts.contains_key("gelf-address") {
        bail!("gelf-address is a required parameter");
    }
    if driver == "awslogs" {
        validate_awslogs(opts)?;
    }
    Ok(())
}

fn go_parse_bool(v: &str) -> Result<bool> {
    match v {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(false),
        _ => bail!("strconv.ParseBool: parsing {:?}: invalid syntax", v),
    }
}

fn validate_awslogs(opts: &BTreeMap<String, String>) -> Result<()> {
    if opts.get("awslogs-group").is_none_or(|g| g.is_empty()) {
        bail!("must specify a value for log opt 'awslogs-group'");
    }
    for k in ["awslogs-create-group", "awslogs-create-stream"] {
        if let Some(v) = opts.get(k) {
            go_parse_bool(v).map_err(|e| anyhow!("must specify valid value for log opt '{}': {}", k, e))?;
        }
    }
    let datetime = opts.contains_key("awslogs-datetime-format");
    let multiline = opts.contains_key("awslogs-multiline-pattern");
    if datetime && multiline {
        bail!("you cannot configure log opt 'awslogs-datetime-format' and 'awslogs-multiline-pattern' at the same time");
    }
    for k in ["awslogs-force-flush-interval-seconds", "awslogs-max-buffered-events"] {
        if let Some(v) = opts.get(k) {
            if v.parse::<i64>().map_or(true, |n| n <= 0) {
                bail!("must specify a positive integer for log opt '{}': {}", k, v);
            }
        }
    }
    match opts.get("awslogs-format").map(String::as_str) {
        None | Some("") => {}
        Some("json/emf") if datetime || multiline => {
            bail!("you cannot configure log opt 'awslogs-datetime-format' or 'awslogs-multiline-pattern' when log opt 'awslogs-format' is set to 'json/emf'")
        }
        Some("json/emf") => {}
        Some(f) => bail!("unsupported log format '{}'", f),
    }
    Ok(())
}

pub fn extra_attrs(c: &Container, opts: &BTreeMap<String, String>) -> BTreeMap<String, String> {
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

pub trait Sink: Send {
    fn send(&mut self, stream: usize, line: &[u8], time: i128);
}

pub fn open(c: &Container) -> Result<Option<Box<dyn Sink>>> {
    let opts = &c.spec.log_opts;
    let tag = opts.get("tag").cloned().unwrap_or_else(|| c.id[..12].to_string());
    let sink: Box<dyn Sink> = match c.spec.log_driver.as_str() {
        "syslog" => Box::new(Syslog::open(opts, tag)?),
        "journald" => Box::new(Journald::open(c, tag)?),
        "gelf" => Box::new(Gelf::open(c, opts)?),
        "fluentd" => Box::new(Fluentd::open(c, opts, tag)?),
        "awslogs" => Box::new(cloud::AwsLogs::open(c, opts)?),
        "splunk" => Box::new(cloud::Splunk::open(c, opts, tag)?),
        "gcplogs" => Box::new(cloud::GcpLogs::open(c, opts)?),
        _ => return Ok(None),
    };
    Ok(Some(sink))
}

fn trim_newline(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\n").unwrap_or(line)
}

enum Transport {
    Unix(UnixDatagram),
    Udp(UdpSocket),
    Tcp(TcpStream),
}

impl Transport {
    fn connect(address: &str) -> Result<Transport> {
        if let Some(path) = address.strip_prefix("unix://").or_else(|| address.strip_prefix("unixgram://")) {
            let s = UnixDatagram::unbound()?;
            s.connect(path).with_context(|| format!("dial unixgram {}", path))?;
            return Ok(Transport::Unix(s));
        }
        if let Some(addr) = address.strip_prefix("udp://") {
            let s = UdpSocket::bind("0.0.0.0:0")?;
            s.connect(addr).with_context(|| format!("dial udp {}", addr))?;
            return Ok(Transport::Udp(s));
        }
        let addr = address.strip_prefix("tcp://").unwrap_or(address);
        Ok(Transport::Tcp(TcpStream::connect(addr).map_err(|e| anyhow!("dial tcp {}: connect: {}", addr, connect_error(&e)))?))
    }

    fn send(&mut self, data: &[u8], frame_newline: bool) {
        match self {
            Transport::Unix(s) => {
                let _ = s.send(data);
            }
            Transport::Udp(s) => {
                let _ = s.send(data);
            }
            Transport::Tcp(s) => {
                let _ = s.write_all(data);
                if frame_newline {
                    let _ = s.write_all(b"\n");
                }
            }
        }
    }
}

fn connect_error(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::ConnectionRefused => "connection refused".into(),
        _ => e.to_string(),
    }
}

struct Syslog {
    transport: Transport,
    facility: u8,
    tag: String,
    local: bool,
    rfc5424: bool,
    hostname: String,
}

impl Syslog {
    fn open(opts: &BTreeMap<String, String>, tag: String) -> Result<Syslog> {
        let address = opts.get("syslog-address").cloned().unwrap_or_else(|| "unix:///dev/log".into());
        let facility = match opts.get("syslog-facility").map(String::as_str).unwrap_or("daemon") {
            "kern" => 0,
            "user" => 1,
            "mail" => 2,
            "daemon" => 3,
            "auth" => 4,
            "syslog" => 5,
            "lpr" => 6,
            "news" => 7,
            "uucp" => 8,
            "cron" => 9,
            "authpriv" => 10,
            "ftp" => 11,
            f => match f.strip_prefix("local").and_then(|n| n.parse::<u8>().ok()).filter(|n| *n <= 7) {
                Some(n) => 16 + n,
                None => bail!("invalid syslog facility"),
            },
        };
        Ok(Syslog {
            local: address.starts_with("unix"),
            transport: Transport::connect(&address)?,
            facility,
            tag,
            rfc5424: opts.get("syslog-format").is_some_and(|f| f.starts_with("rfc5424")),
            hostname: std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_string(),
        })
    }
}

impl Sink for Syslog {
    fn send(&mut self, stream: usize, line: &[u8], time: i128) {
        let pri = self.facility * 8 + if stream == 0 { 6 } else { 3 };
        let msg = String::from_utf8_lossy(trim_newline(line));
        let pid = std::process::id();
        let record = if self.rfc5424 {
            format!("<{}>1 {} {} {} {} - - {}", pri, util::rfc3339(time), self.hostname, self.tag, pid, msg)
        } else if self.local {
            format!("<{}>{} {}[{}]: {}", pri, stamp(time), self.tag, pid, msg)
        } else {
            format!("<{}>{} {} {}[{}]: {}", pri, util::rfc3339(time), self.hostname, self.tag, pid, msg)
        };
        self.transport.send(record.as_bytes(), true);
    }
}

fn stamp(time: i128) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let s = util::rfc3339(time);
    let month: usize = s[5..7].parse().unwrap_or(1);
    let day: u32 = s[8..10].parse().unwrap_or(1);
    format!("{} {:>2} {}", MONTHS[month.saturating_sub(1).min(11)], day, &s[11..19])
}

struct Journald {
    socket: UnixDatagram,
    fields: Vec<(String, String)>,
}

impl Journald {
    fn open(c: &Container, tag: String) -> Result<Journald> {
        let socket = UnixDatagram::unbound()?;
        socket.connect("/run/systemd/journal/socket").map_err(|_| anyhow!("journald is not enabled on this host"))?;
        Ok(Journald {
            socket,
            fields: vec![
                ("CONTAINER_ID".into(), c.id[..12].to_string()),
                ("CONTAINER_ID_FULL".into(), c.id.clone()),
                ("CONTAINER_NAME".into(), c.name.clone()),
                ("CONTAINER_TAG".into(), tag.clone()),
                ("IMAGE_NAME".into(), c.spec.image.clone()),
                ("SYSLOG_IDENTIFIER".into(), tag),
            ],
        })
    }
}

fn journal_field(out: &mut Vec<u8>, key: &str, value: &[u8]) {
    out.extend_from_slice(key.as_bytes());
    if value.contains(&b'\n') {
        out.push(b'\n');
        out.extend_from_slice(&(value.len() as u64).to_le_bytes());
        out.extend_from_slice(value);
        out.push(b'\n');
    } else {
        out.push(b'=');
        out.extend_from_slice(value);
        out.push(b'\n');
    }
}

impl Sink for Journald {
    fn send(&mut self, stream: usize, line: &[u8], _time: i128) {
        let mut out = Vec::new();
        journal_field(&mut out, "MESSAGE", trim_newline(line));
        journal_field(&mut out, "PRIORITY", if stream == 0 { b"6" } else { b"3" });
        for (k, v) in &self.fields {
            journal_field(&mut out, k, v.as_bytes());
        }
        let _ = self.socket.send(&out);
    }
}

struct Gelf {
    transport: Transport,
    compress: bool,
    base: serde_json::Map<String, serde_json::Value>,
    next_id: u64,
}

const GELF_CHUNK: usize = 1420;

impl Gelf {
    fn open(c: &Container, opts: &BTreeMap<String, String>) -> Result<Gelf> {
        let address = opts.get("gelf-address").ok_or_else(|| anyhow!("gelf-address is a required parameter"))?;
        let compress = opts.get("gelf-compression-type").map(String::as_str).unwrap_or("gzip") != "none";
        let mut base = serde_json::Map::new();
        base.insert("version".into(), "1.1".into());
        base.insert("host".into(), std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().into());
        base.insert("_container_id".into(), c.id.clone().into());
        base.insert("_container_name".into(), c.name.clone().into());
        base.insert("_image_id".into(), c.spec.image_id.clone().into());
        base.insert("_image_name".into(), c.spec.image.clone().into());
        base.insert("_command".into(), c.command_line().into());
        base.insert("_tag".into(), opts.get("tag").cloned().unwrap_or_else(|| c.id[..12].to_string()).into());
        base.insert("_created".into(), util::rfc3339(c.created).into());
        Ok(Gelf { transport: Transport::connect(address)?, compress, base, next_id: c.created as u64 })
    }
}

impl Sink for Gelf {
    fn send(&mut self, stream: usize, line: &[u8], time: i128) {
        let mut m = self.base.clone();
        m.insert("short_message".into(), String::from_utf8_lossy(trim_newline(line)).into());
        m.insert("timestamp".into(), serde_json::json!(time as f64 / 1e9));
        m.insert("level".into(), if stream == 0 { 6 } else { 3 }.into());
        let json = serde_json::to_vec(&serde_json::Value::Object(m)).unwrap_or_default();
        let payload = if self.compress {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            let _ = enc.write_all(&json);
            enc.finish().unwrap_or_default()
        } else {
            json
        };
        match &mut self.transport {
            Transport::Udp(_) if payload.len() > GELF_CHUNK => {
                self.next_id = self.next_id.wrapping_add(1);
                let chunks: Vec<&[u8]> = payload.chunks(GELF_CHUNK).take(128).collect();
                for (i, chunk) in chunks.iter().enumerate() {
                    let mut d = vec![0x1e, 0x0f];
                    d.extend_from_slice(&self.next_id.to_be_bytes());
                    d.push(i as u8);
                    d.push(chunks.len() as u8);
                    d.extend_from_slice(chunk);
                    self.transport.send(&d, false);
                }
            }
            Transport::Tcp(s) => {
                let _ = s.write_all(&payload);
                let _ = s.write_all(&[0]);
            }
            t => t.send(&payload, false),
        }
    }
}

struct Fluentd {
    stream: Option<TcpStream>,
    address: String,
    tag: String,
    container_id: String,
    container_name: String,
}

impl Fluentd {
    fn open(c: &Container, opts: &BTreeMap<String, String>, tag: String) -> Result<Fluentd> {
        let address = opts.get("fluentd-address").cloned().unwrap_or_else(|| "localhost:24224".into());
        let address = address.strip_prefix("tcp://").unwrap_or(&address).to_string();
        let lazy = opts.get("fluentd-async").is_some_and(|v| v == "true") || opts.get("fluentd-async-connect").is_some_and(|v| v == "true");
        let stream = if lazy { None } else { Some(TcpStream::connect(&address).map_err(|e| anyhow!("dial tcp {}: connect: {}", address, connect_error(&e)))?) };
        Ok(Fluentd { stream, address, tag, container_id: c.id.clone(), container_name: format!("/{}", c.name) })
    }
}

fn mp_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    match b.len() {
        n if n < 32 => out.push(0xa0 | n as u8),
        n if n < 256 => out.extend_from_slice(&[0xd9, n as u8]),
        n if n < 65536 => {
            out.push(0xda);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(0xdb);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
    }
    out.extend_from_slice(b);
}

impl Sink for Fluentd {
    fn send(&mut self, stream: usize, line: &[u8], time: i128) {
        if self.stream.is_none() {
            self.stream = TcpStream::connect(&self.address).ok();
        }
        let Some(s) = &mut self.stream else { return };
        let mut out = vec![0x93];
        mp_str(&mut out, &self.tag);
        out.push(0xce);
        out.extend_from_slice(&((time / 1_000_000_000) as u32).to_be_bytes());
        out.push(0x84);
        mp_str(&mut out, "container_id");
        mp_str(&mut out, &self.container_id);
        mp_str(&mut out, "container_name");
        mp_str(&mut out, &self.container_name);
        mp_str(&mut out, "source");
        mp_str(&mut out, if stream == 0 { "stdout" } else { "stderr" });
        mp_str(&mut out, "log");
        mp_str(&mut out, &String::from_utf8_lossy(trim_newline(line)));
        if s.write_all(&out).is_err() {
            self.stream = None;
        }
    }
}
