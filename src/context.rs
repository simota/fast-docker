use crate::template::{tabwrite, Template};
use anyhow::{anyhow, bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::net::TcpStream;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const DEFAULT: &str = "default";
const DEFAULT_DESCRIPTION: &str = "Current DOCKER_HOST based configuration";
pub const CONFIG_DIR_ENV: &str = "DOCKER_CONFIG";
const OVERRIDDEN: &str = "Warning: DOCKER_HOST environment variable overrides the active context. To use a context, either set the global --context flag, or unset DOCKER_HOST environment variable.";
const TLS_FILES: [&str; 3] = ["ca.pem", "cert.pem", "key.pem"];
const HEADERS: [(&str, &str); 4] = [("Name", "NAME"), ("Description", "DESCRIPTION"), ("DockerEndpoint", "DOCKER ENDPOINT"), ("Error", "ERROR")];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Address {
    Unix(PathBuf),
    Tcp(String),
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Address::Unix(path) => write!(f, "unix://{}", path.display()),
            Address::Tcp(host) => write!(f, "tcp://{host}"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Tls {
    pub ca: Option<String>,
    pub cert: Option<String>,
    pub key: Option<String>,
    pub skip_verify: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Remote {
    pub address: Address,
    pub tls: Option<Tls>,
    pub tunnel: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Endpoint {
    pub context: String,
    pub remote: Option<Remote>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Selection {
    pub context: Option<String>,
    pub host: Option<String>,
    pub config: Option<String>,
}

#[derive(Debug)]
pub struct Failure {
    pub code: i32,
    pub message: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

fn usage(message: String) -> anyhow::Error {
    Failure { code: 125, message }.into()
}

pub fn exit_code(e: &anyhow::Error) -> i32 {
    e.downcast_ref::<Failure>().map_or(1, |f| f.code)
}

pub fn take_selection(args: &[String]) -> Result<(Selection, Vec<String>)> {
    let mut selection = Selection::default();
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--debug" {
            rest.push(arg.clone());
            continue;
        }
        let (flag, inline) = split_flag(arg);
        let (slot, shown) = match flag {
            "-H" | "--host" => (&mut selection.host, "-H, --host"),
            "-c" | "--context" => (&mut selection.context, "-c, --context"),
            "--config" => (&mut selection.config, "--config"),
            _ => {
                rest.push(arg.clone());
                break;
            }
        };
        let value = inline.map(String::from).or_else(|| it.next().cloned()).ok_or_else(|| usage(format!("flag needs an argument: {flag}")))?;
        if slot.is_some() && matches!(flag, "-H" | "--host") {
            return Err(usage(format!("invalid argument {value:?} for {shown:?} flag: specify only one -H")));
        }
        *slot = Some(value);
    }
    rest.extend(it.cloned());
    if selection.host.is_some() && selection.context.is_some() {
        return Err(Failure { code: 1, message: "conflicting options: cannot specify both --host and --context".into() }.into());
    }
    Ok((selection, rest))
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--") {
        return match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (arg, None),
        };
    }
    match arg.char_indices().nth(2) {
        Some((i, _)) if arg.starts_with('-') => (&arg[..i], Some(arg[i..].strip_prefix('=').unwrap_or(&arg[i..]))),
        _ => (arg, None),
    }
}

pub fn needs_engine(args: &[String]) -> bool {
    let word = |i: usize| args.get(i).map(String::as_str).unwrap_or_default();
    let help = args.iter().take(3).any(|a| a == "--help");
    let client_only = match word(0) {
        "" | "login" | "logout" => true,
        "compose" => word(1).is_empty() || word(1) == "version",
        "system" => word(1) == "service",
        first => first.starts_with('-') || first.starts_with("__"),
    };
    !help && !client_only
}

pub struct Client {
    dir: PathBuf,
    local: PathBuf,
    env: fn(&str) -> Option<String>,
}

pub fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

impl Client {
    pub fn from_env(local: PathBuf) -> Client {
        let dir = process_env(CONFIG_DIR_ENV).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(process_env("HOME").unwrap_or_else(|| "/root".into())).join(".docker"));
        Client { dir, local, env: process_env }
    }

    fn config_path(&self) -> PathBuf {
        self.dir.join("config.json")
    }

    fn config(&self) -> Result<Map<String, Value>> {
        let path = self.config_path();
        match fs::read(&path) {
            Ok(data) if data.is_empty() => Ok(Map::new()),
            Ok(data) => serde_json::from_slice(&data).with_context(|| format!("parse {}", path.display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Map::new()),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    fn configured(&self) -> Result<String> {
        Ok(self.config()?.get("currentContext").and_then(Value::as_str).filter(|c| !c.is_empty()).unwrap_or(DEFAULT).to_string())
    }

    pub fn current(&self, selection: &Selection) -> Result<String> {
        if let Some(name) = selection.context.as_ref().filter(|c| !c.is_empty()) {
            return Ok(name.clone());
        }
        if selection.host.is_some() || (self.env)("DOCKER_HOST").is_some() {
            return Ok(DEFAULT.into());
        }
        match (self.env)("DOCKER_CONTEXT") {
            Some(name) => Ok(name),
            None => self.configured(),
        }
    }

    fn default_host(&self, selection: &Selection) -> Option<String> {
        selection.host.clone().or_else(|| (self.env)("DOCKER_HOST")).filter(|h| !h.trim().is_empty())
    }

    fn local_host(&self) -> String {
        Address::Unix(self.local.clone()).to_string()
    }

    fn default_meta(&self, selection: &Selection) -> Value {
        let host = self.default_host(selection).unwrap_or_else(|| self.local_host());
        json!({"Name": DEFAULT, "Metadata": {}, "Endpoints": {"docker": {"Host": host, "SkipTLSVerify": false}}})
    }

    pub fn resolve(&self, selection: &Selection) -> Result<Endpoint> {
        self.endpoint(selection).map_err(|e| anyhow!("Failed to initialize: unable to resolve docker endpoint: {e:#}"))
    }

    fn endpoint(&self, selection: &Selection) -> Result<Endpoint> {
        let context = self.current(selection)?;
        let (host, tls) = if context == DEFAULT {
            (self.default_host(selection), self.env_tls()?)
        } else {
            let meta = self.load(&context)?;
            let docker = &meta["Endpoints"]["docker"];
            let skip = docker["SkipTLSVerify"].as_bool().unwrap_or(false);
            (docker["Host"].as_str().filter(|h| !h.is_empty()).map(String::from), self.tls(&context, skip)?)
        };
        let Some(host) = host else {
            return Ok(Endpoint { context, remote: None });
        };
        let address = self.parse_host(&host, tls.is_some())?;
        if address == Address::Unix(self.local.clone()) {
            return Ok(Endpoint { context, remote: None });
        }
        let tls = tls.filter(|_| matches!(address, Address::Tcp(_)));
        Ok(Endpoint { context, remote: Some(Remote { address, tls, tunnel: None }) })
    }

    fn parse_host(&self, host: &str, tls: bool) -> Result<Address> {
        let host = host.trim();
        let (scheme, rest) = host.split_once("://").unwrap_or(("tcp", host));
        match scheme {
            "unix" if rest.is_empty() => Ok(Address::Unix(self.local.clone())),
            "unix" => Ok(Address::Unix(PathBuf::from(rest))),
            "tcp" => {
                let authority = rest.split('/').next().unwrap_or_default();
                let port = if tls { 2376 } else { 2375 };
                let (name, given) = match authority.rsplit_once(':') {
                    Some((name, given)) if !given.contains(']') => (name, Some(given)),
                    _ => (authority, None),
                };
                let port = match given.filter(|p| !p.is_empty()) {
                    Some(p) => p.parse::<u16>().map_err(|_| anyhow!("invalid bind address format: {host}"))?,
                    None => port,
                };
                if name.contains(':') && !name.starts_with('[') {
                    bail!("invalid bind address format: {host}");
                }
                Ok(Address::Tcp(format!("{}:{port}", if name.is_empty() { "localhost" } else { name })))
            }
            "ssh" | "npipe" | "fd" | "http" | "https" => bail!("unsupported scheme {scheme:?} in {host:?}: use unix:// or tcp://"),
            _ => bail!("invalid bind address format: {host}"),
        }
    }

    fn env_tls(&self) -> Result<Option<Tls>> {
        let verify = (self.env)("DOCKER_TLS_VERIFY").is_some();
        if !verify && (self.env)("DOCKER_TLS").is_none() {
            return Ok(None);
        }
        let dir = (self.env)("DOCKER_CERT_PATH").map(PathBuf::from).unwrap_or_else(|| self.dir.clone());
        let [ca, cert, key] = TLS_FILES.map(|f| dir.join(f));
        Ok(Some(Tls { ca: if verify { Some(read_text(&ca)?) } else { None }, cert: read_optional(&cert)?, key: read_optional(&key)?, skip_verify: !verify }))
    }

    fn tls(&self, name: &str, skip_verify: bool) -> Result<Option<Tls>> {
        let dir = self.tls_dir(name).join("docker");
        let [ca, cert, key] = TLS_FILES.map(|f| dir.join(f));
        let tls = Tls { ca: read_optional(&ca)?, cert: read_optional(&cert)?, key: read_optional(&key)?, skip_verify };
        Ok(Some(tls).filter(|t| skip_verify || t.ca.is_some() || t.cert.is_some() || t.key.is_some()))
    }

    fn meta_dir(&self, name: &str) -> PathBuf {
        self.dir.join("contexts/meta").join(sha256_hex(name))
    }

    fn tls_dir(&self, name: &str) -> PathBuf {
        self.dir.join("contexts/tls").join(sha256_hex(name))
    }

    fn load(&self, name: &str) -> Result<Value> {
        let path = self.meta_dir(name).join("meta.json");
        let data = fs::read(&path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => anyhow!("context {name:?}: context not found: {}", open_error(&path, &e)),
            _ => anyhow!("context {name:?}: {}", open_error(&path, &e)),
        })?;
        serde_json::from_slice(&data).with_context(|| format!("context {name:?}: parse {}", path.display()))
    }

    fn exists(&self, name: &str) -> bool {
        self.meta_dir(name).join("meta.json").exists()
    }

    fn store(&self, name: &str, meta: &Value) -> Result<()> {
        write_file(&self.meta_dir(name).join("meta.json"), &serde_json::to_vec(meta)?, 0o644, 0o755)
    }

    fn store_tls(&self, name: &str, tls: &BTreeMap<&'static str, Vec<u8>>) -> Result<()> {
        remove_tree(&self.tls_dir(name))?;
        for (file, data) in tls {
            write_file(&self.tls_dir(name).join("docker").join(file), data, 0o600, 0o700)?;
        }
        Ok(())
    }

    fn stored_tls(&self, name: &str) -> Result<BTreeMap<&'static str, Vec<u8>>> {
        let dir = self.tls_dir(name).join("docker");
        TLS_FILES.into_iter().filter_map(|f| read_optional(&dir.join(f)).map(|d| d.map(|d| (f, d.into_bytes()))).transpose()).collect()
    }

    fn all(&self) -> Result<Vec<Value>> {
        let entries = match fs::read_dir(self.dir.join("contexts/meta")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).context("read the context store"),
        };
        let mut found = Vec::new();
        for entry in entries {
            let path = entry?.path().join("meta.json");
            if let Some(text) = read_optional(&path)? {
                found.push(serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?);
            }
        }
        Ok(found)
    }

    fn set_configured(&self, name: &str) -> Result<()> {
        let mut config = self.config()?;
        let before = config.clone();
        if name == DEFAULT {
            config.remove("currentContext");
        } else {
            config.insert("currentContext".into(), json!(name));
        }
        if config == before {
            return Ok(());
        }
        let path = fs::canonicalize(self.config_path()).unwrap_or_else(|_| self.config_path());
        let mode = fs::metadata(&path).map(|m| m.permissions().mode() & 0o777).unwrap_or(0o600);
        let mut data = Vec::new();
        let mut out = serde_json::Serializer::with_formatter(&mut data, serde_json::ser::PrettyFormatter::with_indent(b"\t"));
        config.serialize(&mut out)?;
        write_file(&path, &data, mode, 0o700)
    }

    pub fn command(&self, selection: &Selection, args: &[String]) -> Result<i32> {
        let Some((command, rest)) = args.split_first() else {
            println!("{HELP}");
            return Ok(0);
        };
        let command = match command.as_str() {
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(0);
            }
            "list" => "ls",
            "remove" => "rm",
            other => other,
        };
        let Some((_, usage_line, flags)) = COMMANDS.iter().find(|c| c.0 == command) else {
            bail!("fast-docker: unknown command: fast-docker context {command}\n\nRun 'fast-docker context --help' for more information");
        };
        let help = format!("Usage:  fast-docker context {command}{usage_line}");
        if rest.iter().any(|a| a == "--help" || a == "-h") {
            println!("{help}");
            for f in *flags {
                println!("  {}", f.help());
            }
            return Ok(0);
        }
        let parsed = parse_flags(flags, rest).map_err(|e| usage(format!("{e}\n\n{help}\n\nRun 'fast-docker context {command} --help' for more information")))?;
        let names = &parsed.names;
        let (min, max) = match command {
            "ls" | "show" => (0, 0),
            "inspect" => (0, usize::MAX),
            "rm" => (1, usize::MAX),
            _ => (1, 1),
        };
        if names.len() < min || names.len() > max {
            let wants = match (min, max) {
                (0, _) => "accepts no arguments",
                (_, 1) => "requires 1 argument",
                _ => "requires at least 1 argument",
            };
            bail!("fast-docker: 'fast-docker context {command}' {wants}\n\n{help}\n\nRun 'fast-docker context {command} --help' for more information");
        }
        match command {
            "ls" => self.ls(selection, &parsed),
            "show" => {
                println!("{}", self.current(selection)?);
                Ok(0)
            }
            "inspect" => self.inspect(selection, &parsed),
            "use" => self.use_context(&names[0]),
            "create" => self.create(selection, &names[0], &parsed),
            "update" => self.update(selection, &names[0], &parsed),
            _ => self.rm(selection, &parsed),
        }
    }

    fn rows(&self, selection: &Selection) -> Result<Vec<Value>> {
        let current = self.current(selection)?;
        let row = |name: &str, description: &str, host: &str, error: String| json!({"Name": name, "Description": description, "DockerEndpoint": host, "Current": name == current, "Error": error});
        let host = |meta: &Value| meta["Endpoints"]["docker"]["Host"].as_str().unwrap_or_default().to_string();
        let mut rows = vec![row(DEFAULT, DEFAULT_DESCRIPTION, &host(&self.default_meta(selection)), String::new())];
        for meta in self.all()? {
            let name = meta["Name"].as_str().unwrap_or_default();
            rows.push(row(name, meta["Metadata"]["Description"].as_str().unwrap_or_default(), &host(&meta), String::new()));
        }
        if !rows.iter().any(|r| r["Current"] == true) {
            let error = self.load(&current).err().map(|e| format!("{e:#}")).unwrap_or_default();
            rows.push(row(&current, "", "", error));
        }
        rows.sort_by_key(|r| natural_key(r["Name"].as_str().unwrap_or_default()));
        Ok(rows)
    }

    fn ls(&self, selection: &Selection, parsed: &Parsed) -> Result<i32> {
        let mut rows = self.rows(selection)?;
        let format = parsed.last("--format").unwrap_or("table");
        if parsed.has("--quiet") {
            for r in &rows {
                println!("{}", r["Name"].as_str().unwrap_or_default());
            }
            return Ok(0);
        }
        match format.strip_prefix("table").map(str::trim_start) {
            Some(body) => {
                for r in &mut rows {
                    if r["Current"] == true {
                        r["Name"] = json!(format!("{} *", r["Name"].as_str().unwrap_or_default()));
                    }
                    r["Error"] = json!(ellipsis(r["Error"].as_str().unwrap_or_default(), 45));
                }
                let body = if body.is_empty() { "{{.Name}}\t{{.Description}}\t{{.DockerEndpoint}}\t{{.Error}}" } else { body };
                let template = Template::new(body)?;
                let header: Map<String, Value> = HEADERS.iter().map(|(k, h)| (k.to_string(), json!(h))).collect();
                let cells = |v: &Value| Ok(template.render(v)?.split('\t').map(String::from).collect());
                let lines: Vec<Vec<String>> = std::iter::once(&Value::Object(header)).chain(&rows).map(cells).collect::<Result<_>>()?;
                print!("{}", tabwrite(&lines));
            }
            None if format == "json" => rows.iter().for_each(|r| println!("{r}")),
            None => {
                let template = Template::new(format)?;
                for r in &rows {
                    println!("{}", template.render(r)?);
                }
            }
        }
        if (self.env)("DOCKER_HOST").is_some() {
            eprintln!("{OVERRIDDEN}");
        }
        Ok(0)
    }

    fn describe(&self, selection: &Selection, name: &str) -> Result<Value> {
        if name == DEFAULT {
            let mut meta = self.default_meta(selection);
            meta["TLSMaterial"] = json!({});
            meta["Storage"] = json!({"MetadataPath": "<IN MEMORY>", "TLSPath": "<IN MEMORY>"});
            return Ok(meta);
        }
        let mut meta = self.load(name)?;
        let files: Vec<&str> = self.stored_tls(name)?.into_keys().collect();
        meta["TLSMaterial"] = if files.is_empty() { json!({}) } else { json!({"docker": files}) };
        meta["Storage"] = json!({"MetadataPath": self.meta_dir(name), "TLSPath": self.tls_dir(name)});
        Ok(meta)
    }

    fn inspect(&self, selection: &Selection, parsed: &Parsed) -> Result<i32> {
        let names = if parsed.names.is_empty() { vec![self.current(selection)?] } else { parsed.names.clone() };
        let (mut found, mut errors) = (Vec::new(), Vec::new());
        for name in &names {
            match self.describe(selection, name) {
                Ok(v) => found.push(v),
                Err(e) => errors.push(format!("{e:#}")),
            }
        }
        match parsed.last("--format").filter(|f| !f.is_empty()) {
            Some("json") => println!("{}", Value::Array(found)),
            Some(f) => {
                let template = Template::new(f).map_err(|e| anyhow!("template parsing error: {e}"))?.missing_key_error();
                for v in &found {
                    println!("{}", template.render(v).map_err(|e| anyhow!("template parsing error: {e}"))?);
                }
            }
            None => {
                let mut data = Vec::new();
                let mut out = serde_json::Serializer::with_formatter(&mut data, serde_json::ser::PrettyFormatter::with_indent(b"    "));
                found.serialize(&mut out)?;
                println!("{}", String::from_utf8(data)?);
            }
        }
        if errors.is_empty() {
            return Ok(0);
        }
        bail!("{}", errors.join("\n"))
    }

    fn use_context(&self, name: &str) -> Result<i32> {
        if name != DEFAULT {
            validate_name(name)?;
            self.load(name)?;
        }
        self.set_configured(name)?;
        println!("{name}");
        eprintln!("Current context is now {name:?}");
        if name != DEFAULT && (self.env)("DOCKER_HOST").is_some() {
            eprintln!("Warning: DOCKER_HOST environment variable overrides the active context. To use {name:?}, either set the global --context flag, or unset DOCKER_HOST environment variable.");
        }
        Ok(0)
    }

    fn source(&self, selection: &Selection, name: &str) -> Result<(Value, BTreeMap<&'static str, Vec<u8>>)> {
        if name != DEFAULT {
            return Ok((self.load(name)?, self.stored_tls(name)?));
        }
        let mut meta = self.default_meta(selection);
        meta["Metadata"]["Description"] = json!(DEFAULT_DESCRIPTION);
        let mut files = BTreeMap::new();
        if let Some(tls) = self.env_tls()? {
            meta["Endpoints"]["docker"]["SkipTLSVerify"] = json!(tls.skip_verify);
            for (file, data) in TLS_FILES.into_iter().zip([tls.ca, tls.cert, tls.key]) {
                if let Some(data) = data {
                    files.insert(file, data.into_bytes());
                }
            }
        }
        Ok((meta, files))
    }

    fn docker_endpoint(&self, selection: &Selection, pairs: &[&str]) -> Result<(Value, BTreeMap<&'static str, Vec<u8>>)> {
        let mut config: BTreeMap<&str, &str> = BTreeMap::new();
        for pair in pairs.iter().flat_map(|p| p.split(',')) {
            let (k, v) = pair.split_once('=').ok_or_else(|| usage(format!("invalid argument {pair:?} for \"--docker\" flag: {pair} must be formatted as key=value")))?;
            config.insert(k, v);
        }
        let build = || -> Result<(Value, BTreeMap<&'static str, Vec<u8>>)> {
            if let Some(k) = config.keys().find(|k| !["from", "host", "ca", "cert", "key", "skip-tls-verify"].contains(k)) {
                bail!("unrecognized config key: {k}");
            }
            if let Some(from) = config.get("from") {
                let (meta, tls) = self.source(selection, from)?;
                return Ok((meta["Endpoints"]["docker"].clone(), tls));
            }
            let mut files = BTreeMap::new();
            for (key, file) in ["ca", "cert", "key"].into_iter().zip(TLS_FILES) {
                if let Some(path) = config.get(key).filter(|p| !p.is_empty()) {
                    files.insert(file, read_text(Path::new(path))?.into_bytes());
                }
            }
            if files.contains_key("cert.pem") != files.contains_key("key.pem") {
                bail!("invalid docker endpoint options: cert and key must be given together");
            }
            let skip = match config.get("skip-tls-verify").copied().unwrap_or("false") {
                "1" | "t" | "T" | "true" | "TRUE" | "True" => true,
                "0" | "f" | "F" | "false" | "FALSE" | "False" => false,
                other => bail!("skip-tls-verify: parsing {other:?}: invalid syntax"),
            };
            let mut docker = json!({"SkipTLSVerify": skip});
            if let Some(host) = config.get("host").filter(|h| !h.is_empty()) {
                if !host.contains("://") {
                    bail!("unable to apply docker endpoint options: unable to parse docker host `{host}`");
                }
                docker["Host"] = json!(host);
            }
            Ok((docker, files))
        };
        build().map_err(|e| anyhow!("unable to create docker endpoint config: {e:#}"))
    }

    fn create(&self, selection: &Selection, name: &str, parsed: &Parsed) -> Result<i32> {
        validate_name(name)?;
        if self.exists(name) {
            bail!("context {name:?} already exists");
        }
        let docker = parsed.all("--docker");
        let from = parsed.last("--from").filter(|f| !f.is_empty());
        if from.is_some() && !docker.is_empty() {
            bail!("cannot use --docker flag when --from is set");
        }
        let (mut meta, tls) = if docker.is_empty() {
            self.source(selection, &from.map_or_else(|| self.current(selection), |f| Ok(f.to_string()))?)?
        } else {
            let (endpoint, tls) = self.docker_endpoint(selection, &docker)?;
            (json!({"Metadata": {}, "Endpoints": {"docker": endpoint}}), tls)
        };
        meta["Name"] = json!(name);
        if let Some(d) = parsed.last("--description") {
            meta["Metadata"]["Description"] = json!(d);
        }
        self.store_tls(name, &tls)?;
        self.store(name, &meta)?;
        println!("{name}");
        eprintln!("Successfully created context {name:?}");
        Ok(0)
    }

    fn update(&self, selection: &Selection, name: &str, parsed: &Parsed) -> Result<i32> {
        validate_name(name)?;
        let mut meta = self.load(name)?;
        if let Some(d) = parsed.last("--description") {
            meta["Metadata"]["Description"] = json!(d);
        }
        let docker = parsed.all("--docker");
        if !docker.is_empty() {
            let (endpoint, tls) = self.docker_endpoint(selection, &docker)?;
            let stored = &mut meta["Endpoints"]["docker"];
            if !stored.is_object() {
                *stored = json!({});
            }
            for key in ["Host", "SkipTLSVerify"] {
                match endpoint.get(key) {
                    Some(v) => stored[key] = v.clone(),
                    None => {
                        stored.as_object_mut().map(|o| o.remove(key));
                    }
                }
            }
            self.store_tls(name, &tls)?;
        }
        self.store(name, &meta)?;
        println!("{name}");
        eprintln!("Successfully updated context {name:?}");
        Ok(0)
    }

    fn rm(&self, selection: &Selection, parsed: &Parsed) -> Result<i32> {
        let force = parsed.has("--force");
        let current = self.current(selection)?;
        let configured = self.configured()?;
        let mut errors = Vec::new();
        for name in &parsed.names {
            let removed = || -> Result<()> {
                if name == DEFAULT {
                    bail!("context \"default\" cannot be removed");
                }
                if !force && !self.exists(name) {
                    bail!("context {name:?} does not exist");
                }
                if *name == current || *name == configured {
                    if !force {
                        bail!("context {name:?} is in use, set -f flag to force remove");
                    }
                    if *name == configured {
                        self.set_configured(DEFAULT)?;
                    }
                }
                remove_tree(&self.meta_dir(name))?;
                remove_tree(&self.tls_dir(name))
            };
            match removed() {
                Ok(()) => println!("{name}"),
                Err(e) => errors.push(format!("{e:#}")),
            }
        }
        if errors.is_empty() {
            return Ok(0);
        }
        bail!("{}", errors.join("\n"))
    }
}

struct Flag {
    long: &'static str,
    short: Option<&'static str>,
    value: bool,
    text: &'static str,
}

impl Flag {
    fn help(&self) -> String {
        let name = format!("{}{}{}", self.short.map(|s| format!("{s}, ")).unwrap_or_else(|| "    ".into()), self.long, if self.value { " VALUE" } else { "" });
        format!("{name:<28}{}", self.text)
    }
}

const DESCRIPTION: Flag = Flag { long: "--description", short: None, value: true, text: "Description of the context" };
const DOCKER: Flag = Flag { long: "--docker", short: None, value: true, text: "Set the endpoint: host=, ca=, cert=, key=, skip-tls-verify=, from= (comma separated)" };

type Command = (&'static str, &'static str, &'static [Flag]);

const COMMANDS: [Command; 7] = [
    ("create", " [OPTIONS] CONTEXT", &[DESCRIPTION, DOCKER, Flag { long: "--from", short: None, value: true, text: "Create from a named context" }]),
    ("inspect", " [OPTIONS] [CONTEXT...]", &[Flag { long: "--format", short: Some("-f"), value: true, text: "Use json or a Go template" }]),
    ("ls", " [OPTIONS]", &[Flag { long: "--format", short: None, value: true, text: "Use json, table or a Go template" }, Flag { long: "--quiet", short: Some("-q"), value: false, text: "Show only context names" }]),
    ("rm", " [OPTIONS] CONTEXT [CONTEXT...]", &[Flag { long: "--force", short: Some("-f"), value: false, text: "Remove a context that is in use" }]),
    ("show", "", &[]),
    ("update", " [OPTIONS] CONTEXT", &[DESCRIPTION, DOCKER]),
    ("use", " CONTEXT", &[]),
];

const HELP: &str = "Usage:  fast-docker context COMMAND

Manage contexts

Commands:
  create      Create a context
  inspect     Display detailed information on one or more contexts
  ls          List contexts
  rm          Remove one or more contexts
  show        Print the name of the current context
  update      Update a context
  use         Set the default docker context

Run 'fast-docker context COMMAND --help' for more information on a command.";

#[derive(Default)]
struct Parsed {
    flags: Vec<(&'static str, String)>,
    names: Vec<String>,
}

impl Parsed {
    fn all(&self, flag: &str) -> Vec<&str> {
        self.flags.iter().filter(|(f, _)| *f == flag).map(|(_, v)| v.as_str()).collect()
    }

    fn last(&self, flag: &str) -> Option<&str> {
        self.all(flag).pop()
    }

    fn has(&self, flag: &str) -> bool {
        self.last(flag).is_some_and(|v| v != "false")
    }
}

fn parse_flags(flags: &[Flag], args: &[String]) -> Result<Parsed> {
    let mut parsed = Parsed::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--" {
            parsed.names.extend(it.cloned());
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            parsed.names.push(arg.clone());
            continue;
        }
        let (name, inline) = split_flag(arg);
        let flag = flags.iter().find(|f| f.long == name || f.short == Some(name)).ok_or_else(|| anyhow!("unknown flag: {name}"))?;
        let value = match (inline, flag.value) {
            (Some(v), _) => v.to_string(),
            (None, false) => "true".into(),
            (None, true) => it.next().cloned().ok_or_else(|| anyhow!("flag needs an argument: {name}"))?,
        };
        parsed.flags.push((flag.long, value));
    }
    Ok(parsed)
}

fn validate_name(name: &str) -> Result<()> {
    if name == DEFAULT {
        bail!("\"default\" is a reserved context name");
    }
    let valid = name.len() >= 2 && name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.chars().all(|c| c.is_ascii_alphanumeric() || "_.+-".contains(c));
    if !valid {
        bail!("context name {name:?} is invalid, names are validated against regexp \"^[a-zA-Z0-9][a-zA-Z0-9_.+-]+$\"");
    }
    Ok(())
}

fn natural_key(name: &str) -> Vec<(bool, u64, String)> {
    let mut key = Vec::new();
    let mut rest = name;
    while !rest.is_empty() {
        let digits = rest.starts_with(|c: char| c.is_ascii_digit());
        let end = rest.find(|c: char| c.is_ascii_digit() != digits).unwrap_or(rest.len());
        let (part, tail) = rest.split_at(end);
        key.push((!digits, part.parse().unwrap_or(u64::MAX), part.to_string()));
        rest = tail;
    }
    key
}

fn ellipsis(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    text.chars().take(width - 1).chain(['…']).collect()
}

pub fn dial(address: &Address) -> io::Result<UnixStream> {
    match address {
        Address::Unix(path) => UnixStream::connect(path),
        Address::Tcp(host) => {
            let stream = TcpStream::connect(host.as_str())?;
            stream.set_nodelay(true)?;
            Ok(UnixStream::from(OwnedFd::from(stream)))
        }
    }
}

pub fn dial_error(address: &Address, e: &io::Error) -> String {
    if e.kind() == io::ErrorKind::PermissionDenied {
        return format!("permission denied while trying to connect to the docker API at {address}");
    }
    let target = match address {
        Address::Unix(path) => format!("dial unix {}", path.display()),
        Address::Tcp(host) => format!("dial tcp {host}"),
    };
    format!("failed to connect to the docker API at {address}; check if the path is correct and if the daemon is running: {target}: connect: {}", os_error(e))
}

fn os_error(e: &io::Error) -> String {
    let text = e.to_string();
    let mut text = text.split(" (os error").next().unwrap_or_default().to_string();
    if let Some(first) = text.get_mut(..1) {
        first.make_ascii_lowercase();
    }
    text
}

fn open_error(path: &Path, e: &io::Error) -> String {
    format!("open {}: {}", path.display(), os_error(e))
}

fn read_text(path: &Path) -> Result<String> {
    fs::read_to_string(path).map_err(|e| anyhow!("{}", open_error(path, &e)))
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow!("{}", open_error(path, &e))),
    }
}

fn remove_tree(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e).with_context(|| format!("remove {}", path.display())),
        _ => Ok(()),
    }
}

fn write_file(path: &Path, data: &[u8], mode: u32, dir_mode: u32) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().ok_or_else(|| anyhow!("{} has no parent directory", path.display()))?;
    fs::DirBuilder::new().recursive(true).mode(dir_mode).create(dir).with_context(|| format!("create {}", dir.display()))?;
    let tmp = dir.join(format!(".tmp-{}-{}", std::process::id(), SEQUENCE.fetch_add(1, Ordering::Relaxed)));
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)
        .and_then(|mut f| io::Write::write_all(&mut f, data))
        .and_then(|_| fs::rename(&tmp, path));
    if let Err(e) = written {
        return Err(match fs::remove_file(&tmp) {
            Err(cleanup) if cleanup.kind() != io::ErrorKind::NotFound => anyhow!("write {}: {e}; remove {}: {cleanup}", path.display(), tmp.display()),
            _ => anyhow!("write {}: {e}", path.display()),
        });
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn sha256_hex(name: &str) -> String {
    extern "C" {
        fn CC_SHA256(data: *const u8, len: u32, digest: *mut u8) -> *mut u8;
    }
    let mut digest = [0u8; 32];
    unsafe { CC_SHA256(name.as_ptr(), name.len() as u32, digest.as_mut_ptr()) };
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(target_os = "linux")]
fn sha256_hex(name: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Home(PathBuf);

    impl Home {
        fn new() -> Home {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!("fast-docker-context-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            fs::create_dir_all(&dir).unwrap();
            Home(dir)
        }

        fn client(&self, env: fn(&str) -> Option<String>) -> Client {
            Client { dir: self.0.clone(), local: "/local.sock".into(), env }
        }

        fn run(&self, line: &str) -> Result<i32> {
            self.client(|_| None).command(&Selection::default(), &words(line))
        }

        fn meta(&self, name: &str) -> Value {
            self.client(|_| None).load(name).unwrap()
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(String::from).collect()
    }

    fn chosen(line: &str) -> Selection {
        take_selection(&words(line)).unwrap().0
    }

    fn unix(path: &str) -> Option<Remote> {
        Some(Remote { address: Address::Unix(path.into()), tls: None, tunnel: None })
    }

    #[test]
    fn global_flags_end_at_the_command() {
        let (s, rest) = take_selection(&words("--debug -H unix:///a run -H b --context c")).unwrap();
        assert_eq!(s, Selection { host: Some("unix:///a".into()), ..Default::default() });
        assert_eq!(rest, words("--debug run -H b --context c"));
        assert_eq!(chosen("--context=x ps").context.as_deref(), Some("x"));
        assert_eq!(chosen("-cx ps").context.as_deref(), Some("x"));
        assert_eq!(take_selection(&words("--config d login --config e")).unwrap(), (Selection { config: Some("d".into()), ..Default::default() }, words("login --config e")));
        assert_eq!(exit_code(&take_selection(&words("-H a --context b ps")).unwrap_err()), 1);
        assert_eq!(exit_code(&take_selection(&words("-H a -H b ps")).unwrap_err()), 125);
        assert_eq!(exit_code(&take_selection(&words("-H")).unwrap_err()), 125);
    }

    #[test]
    fn endpoint_precedence() {
        let home = Home::new();
        for n in ["flag", "env", "conf"] {
            home.run(&format!("create {n} --docker host=unix:///{n}.sock")).unwrap();
        }
        let none = Selection::default();
        assert_eq!(home.client(|_| None).resolve(&none).unwrap(), Endpoint { context: "default".into(), remote: None });
        home.run("use conf").unwrap();
        assert_eq!(home.client(|_| None).resolve(&none).unwrap(), Endpoint { context: "conf".into(), remote: unix("/conf.sock") });
        let ctx: fn(&str) -> Option<String> = |k| (k == "DOCKER_CONTEXT").then(|| "env".into());
        assert_eq!(home.client(ctx).resolve(&none).unwrap().remote, unix("/env.sock"));
        let both: fn(&str) -> Option<String> = |k| match k {
            "DOCKER_CONTEXT" => Some("env".into()),
            "DOCKER_HOST" => Some("unix:///host.sock".into()),
            _ => None,
        };
        assert_eq!(home.client(both).resolve(&none).unwrap(), Endpoint { context: "default".into(), remote: unix("/host.sock") });
        assert_eq!(home.client(both).resolve(&chosen("-H unix:///h ps")).unwrap().remote, unix("/h"));
        assert_eq!(home.client(both).resolve(&chosen("--context flag ps")).unwrap(), Endpoint { context: "flag".into(), remote: unix("/flag.sock") });
        assert_eq!(home.client(both).current(&none).unwrap(), "default");
        assert_eq!(home.client(|_| None).resolve(&chosen("-H unix:///local.sock ps")).unwrap().remote, None);
    }

    #[test]
    fn unusable_endpoints_are_errors() {
        let home = Home::new();
        let c = home.client(|_| None);
        let missing = c.resolve(&chosen("--context nope ps")).unwrap_err().to_string();
        assert!(missing.starts_with("Failed to initialize: unable to resolve docker endpoint: context \"nope\": context not found: open "), "{missing}");
        assert!(missing.ends_with("/contexts/meta/ca3704aa0b06f5954c79ee837faa152d84d6b2d42838f0637a15eda8337dbdce/meta.json: no such file or directory"), "{missing}");
        for host in ["ssh://u@h", "npipe:////./pipe/x", "foo://x", "tcp://h:notaport", "https://h"] {
            assert!(c.resolve(&Selection { host: Some(host.into()), ..Default::default() }).is_err(), "{host}");
        }
    }

    #[test]
    fn tcp_hosts() {
        let home = Home::new();
        let parse = |h: &str, tls| home.client(|_| None).parse_host(h, tls).unwrap().to_string();
        assert_eq!(parse("tcp://h", false), "tcp://h:2375");
        assert_eq!(parse("tcp://h", true), "tcp://h:2376");
        assert_eq!(parse("tcp://[::1]:9", false), "tcp://[::1]:9");
        assert_eq!(parse("tcp://[::1]", false), "tcp://[::1]:2375");
        assert_eq!(parse("127.0.0.1:1", false), "tcp://127.0.0.1:1");
    }

    #[test]
    fn use_changes_only_the_current_context() {
        let home = Home::new();
        let path = home.0.join("config.json");
        let original = json!({"auths": {"r": {"auth": "eA=="}}, "zeta": 1, "alpha": {"b": [1, 2]}});
        fs::write(&path, original.to_string()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        home.run("create aa --docker host=unix:///a").unwrap();
        home.run("use aa").unwrap();
        let mut after: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(after["currentContext"], "aa");
        after.as_object_mut().unwrap().remove("currentContext");
        assert_eq!(after, original);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
        assert!(home.run("use nope").is_err());
        home.run("use default").unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(), original);
    }

    #[test]
    fn update_keeps_unknown_metadata() {
        let home = Home::new();
        home.run("create aa --description d --docker host=unix:///a").unwrap();
        let mut meta = home.meta("aa");
        meta["Metadata"]["otel"] = json!({"X": 1});
        meta["Endpoints"]["docker"]["Extra"] = json!(1);
        meta["Endpoints"]["other"] = json!({"Host": "k"});
        meta["Top"] = json!(5);
        home.client(|_| None).store("aa", &meta).unwrap();
        home.run("update aa --description again --docker host=unix:///b").unwrap();
        meta["Metadata"]["Description"] = json!("again");
        meta["Endpoints"]["docker"]["Host"] = json!("unix:///b");
        assert_eq!(home.meta("aa"), meta);
    }

    #[test]
    fn tls_material_is_private_and_follows_the_context() {
        let home = Home::new();
        for f in ["ca", "cert", "key"] {
            fs::write(home.0.join(f), format!("{f}-pem")).unwrap();
        }
        let d = home.0.display();
        home.run(&format!("create tt --docker host=tcp://h:1,ca={d}/ca,cert={d}/cert,key={d}/key,skip-tls-verify=true")).unwrap();
        home.run("create copy --from tt").unwrap();
        let tls = Tls { ca: Some("ca-pem".into()), cert: Some("cert-pem".into()), key: Some("key-pem".into()), skip_verify: true };
        for name in ["tt", "copy"] {
            let e = home.client(|_| None).resolve(&chosen(&format!("--context {name} ps"))).unwrap();
            assert_eq!(e.remote.unwrap().tls.as_ref(), Some(&tls));
        }
        let key = home.client(|_| None).tls_dir("tt").join("docker/key.pem");
        assert_eq!(fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o600);
        home.run("update tt --docker host=tcp://h:2").unwrap();
        assert!(!key.exists());
        home.run("rm copy").unwrap();
        assert!(!home.client(|_| None).tls_dir("copy").exists());
    }

    #[test]
    fn contexts_in_use_need_force() {
        let home = Home::new();
        home.run("create aa --docker host=unix:///a").unwrap();
        assert!(home.run("create aa --docker host=unix:///a").is_err());
        home.run("use aa").unwrap();
        assert!(home.run("rm aa").is_err());
        assert!(home.run("rm default").is_err());
        assert!(home.run("rm nope").is_err());
        home.run("rm -f aa").unwrap();
        assert_eq!(home.client(|_| None).configured().unwrap(), "default");
    }

    #[test]
    fn listing_marks_the_context_in_use() {
        let home = Home::new();
        home.run("create aa --docker host=unix:///a").unwrap();
        home.run("use aa").unwrap();
        let current = |env| -> Vec<(String, bool)> {
            home.client(env).rows(&Selection::default()).unwrap().iter().map(|r| (r["Name"].as_str().unwrap().to_string(), r["Current"] == true)).collect()
        };
        assert_eq!(current(|_| None), [("aa".to_string(), true), ("default".to_string(), false)]);
        assert_eq!(current(|k| (k == "DOCKER_HOST").then(|| "unix:///x".into())), [("aa".to_string(), false), ("default".to_string(), true)]);
        let missing = home.client(|k| (k == "DOCKER_CONTEXT").then(|| "gone".into())).rows(&Selection::default()).unwrap();
        assert!(missing[2]["Error"].as_str().unwrap().contains("context not found"));
        let keys: Vec<&String> = missing[0].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["Current", "Description", "DockerEndpoint", "Error", "Name"]);
    }

    #[test]
    fn bad_command_lines() {
        let home = Home::new();
        for line in ["create", "create a", "create default", "create b@d", "create qq --docker bogus=1", "create qq --docker host=foo", "create qq --docker skip-tls-verify=maybe", "ls extra", "show x", "use", "rm", "export aa", "update nope"] {
            assert!(home.run(line).is_err(), "{line}");
        }
        assert_eq!(exit_code(&home.run("inspect --bogus").unwrap_err()), 125);
        assert!(!home.client(|_| None).exists("qq"));
    }

    #[test]
    fn help_and_client_commands_do_not_resolve() {
        for line in ["", "--help", "run --help", "compose up --help", "compose version", "login", "system service --socket x", "__shim x"] {
            assert!(!needs_engine(&words(line)), "{line}");
        }
        for line in ["ps", "compose ls", "run alpine ls --help", "system df"] {
            assert!(needs_engine(&words(line)), "{line}");
        }
    }
}

#[cfg(test)]
#[path = "bug_pbt/context_g9.rs"]
mod bug_pbt_g9;
