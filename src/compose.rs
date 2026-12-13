use crate::container::{self, Container};
use crate::{api, exec, format, logs, tty, util};
use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, Subcommand};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const COMPOSE_VERSION: &str = "2.32.4";
const L_PROJECT: &str = "com.docker.compose.project";
const L_SERVICE: &str = "com.docker.compose.service";
const L_NUMBER: &str = "com.docker.compose.container-number";
const L_ONEOFF: &str = "com.docker.compose.oneoff";
const L_HASH: &str = "com.docker.compose.config-hash";
const L_VERSION: &str = "com.docker.compose.version";
const L_FILES: &str = "com.docker.compose.project.config_files";
const L_WORKDIR: &str = "com.docker.compose.project.working_dir";
const L_DEPENDS: &str = "com.docker.compose.depends_on";
const L_IMAGE: &str = "com.docker.compose.image";
const L_NETWORK: &str = "com.docker.compose.network";
const L_VOLUME: &str = "com.docker.compose.volume";
const L_SLUG: &str = "com.docker.compose.slug";
const FILE_NAMES: [&str; 4] = ["compose.yaml", "compose.yml", "docker-compose.yaml", "docker-compose.yml"];
const OVERRIDE_NAMES: [&str; 4] = ["compose.override.yaml", "compose.override.yml", "docker-compose.override.yaml", "docker-compose.override.yml"];

#[derive(Args)]
#[command(about = "Define and run multi-container applications with Docker")]
pub struct ComposeArgs {
    #[arg(short = 'f', long = "file", help = "Read a Compose file (repeat to merge)")]
    file: Vec<String>,
    #[arg(short = 'p', long = "project-name", help = "Set the project name")]
    project_name: Option<String>,
    #[arg(long = "project-directory", help = "Set the base directory for relative paths")]
    project_directory: Option<String>,
    #[arg(long = "env-file", help = "Read variables from a file")]
    env_file: Vec<String>,
    #[arg(long, help = "Enable a service profile")]
    profile: Vec<String>,
    #[arg(long, help = "Ignored (compatibility only)")]
    progress: Option<String>,
    #[arg(long, help = "Ignored (compatibility only)")]
    ansi: Option<String>,
    #[arg(long, help = "Ignored (compatibility only)")]
    parallel: Option<i64>,
    #[arg(long = "dry-run", help = "Unsupported. The command will not run.")]
    dry_run: bool,
    #[arg(long, help = "Ignored (compatibility only)")]
    compatibility: bool,
    #[command(subcommand)]
    cmd: ComposeCmd,
}

#[derive(Subcommand)]
#[command(defer = true)]
enum ComposeCmd {
    #[command(about = "Create and start service containers", after_help = "Example:\n  fast-docker compose up -d\n  fast-docker compose ps -a\n  fast-docker compose logs --tail 20")]
    Up {
        #[arg(short = 'd', long, help = "Run services in the background")]
        detach: bool,
        #[arg(long, help = "Build images before starting")]
        build: bool,
        #[arg(long = "no-build", help = "Skip image builds")]
        no_build: bool,
        #[arg(long = "force-recreate", help = "Replace unchanged containers too")]
        force_recreate: bool,
        #[arg(long = "no-recreate", help = "Keep existing containers")]
        no_recreate: bool,
        #[arg(long = "no-deps", help = "Skip dependencies")]
        no_deps: bool,
        #[arg(long = "no-start", help = "Create without starting")]
        no_start: bool,
        #[arg(long = "remove-orphans", help = "Remove containers for deleted services")]
        remove_orphans: bool,
        #[arg(long, help = "Set replicas as SERVICE=N")]
        scale: Vec<String>,
        #[arg(long, help = "Wait for services to be ready")]
        wait: bool,
        #[arg(long = "wait-timeout", help = "Limit --wait in seconds")]
        wait_timeout: Option<u64>,
        #[arg(short = 't', long, help = "Set stop timeout in seconds")]
        timeout: Option<i64>,
        #[arg(long = "abort-on-container-exit", help = "Stop services when one exits")]
        abort_on_container_exit: bool,
        #[arg(long = "exit-code-from", help = "Return a service's exit code")]
        exit_code_from: Option<String>,
        #[arg(long, help = "Set the image pull policy")]
        pull: Option<String>,
        #[arg(long = "quiet-pull", help = "Hide pull progress")]
        quiet_pull: bool,
        #[arg(long = "no-log-prefix", help = "Omit container names from logs")]
        no_log_prefix: bool,
        #[arg(long = "no-color", help = "Ignored (compatibility only)")]
        no_color: bool,
        #[arg(long = "always-recreate-deps", help = "Ignored (compatibility only)")]
        always_recreate_deps: bool,
        /// Watch files and refresh containers on change
        #[arg(short = 'w', long)]
        watch: bool,
        services: Vec<String>,
    },
    #[command(about = "Create service containers without starting them")]
    Create {
        #[arg(long)]
        build: bool,
        #[arg(long = "no-build")]
        no_build: bool,
        #[arg(long = "force-recreate")]
        force_recreate: bool,
        #[arg(long = "no-recreate")]
        no_recreate: bool,
        #[arg(long = "remove-orphans")]
        remove_orphans: bool,
        #[arg(long)]
        scale: Vec<String>,
        #[arg(long)]
        pull: Option<String>,
        services: Vec<String>,
    },
    #[command(about = "Stop and remove containers and project networks")]
    Down {
        #[arg(short = 'v', long, help = "Delete project volumes too")]
        volumes: bool,
        #[arg(long, help = "Remove images (local or all)")]
        rmi: Option<String>,
        #[arg(long = "remove-orphans", help = "Remove containers for deleted services")]
        remove_orphans: bool,
        #[arg(short = 't', long, help = "Set stop timeout in seconds")]
        timeout: Option<i64>,
        services: Vec<String>,
    },
    #[command(about = "Start existing service containers")]
    Start {
        services: Vec<String>,
    },
    #[command(about = "Stop services without removing containers")]
    Stop {
        #[arg(short = 't', long, help = "Set stop timeout in seconds")]
        timeout: Option<i64>,
        services: Vec<String>,
    },
    #[command(about = "Restart service containers")]
    Restart {
        #[arg(short = 't', long)]
        timeout: Option<i64>,
        #[arg(long = "no-deps")]
        no_deps: bool,
        services: Vec<String>,
    },
    #[command(about = "Remove stopped service containers")]
    Rm {
        #[arg(short = 'f', long, help = "Skip confirmation")]
        force: bool,
        #[arg(short = 's', long, help = "Stop containers first")]
        stop: bool,
        #[arg(short = 'v', long, help = "Remove anonymous volumes too")]
        volumes: bool,
        services: Vec<String>,
    },
    #[command(about = "Send a signal to service containers")]
    Kill {
        #[arg(short = 's', long, default_value = "SIGKILL")]
        signal: String,
        #[arg(long = "remove-orphans")]
        remove_orphans: bool,
        services: Vec<String>,
    },
    #[command(about = "Suspend service processes")]
    Pause {
        services: Vec<String>,
    },
    #[command(about = "Resume suspended service processes")]
    Unpause {
        services: Vec<String>,
    },
    #[command(about = "List service containers")]
    Ps {
        #[arg(short = 'a', long, help = "Include stopped containers")]
        all: bool,
        #[arg(short = 'q', long, help = "Show only container IDs")]
        quiet: bool,
        #[arg(long = "services", help = "Show only service names")]
        list_services: bool,
        #[arg(long, help = "Use json or a Go template")]
        format: Option<String>,
        #[arg(long, help = "Select a state, e.g. exited")]
        status: Vec<String>,
        #[arg(long, help = "Match status=STATE")]
        filter: Vec<String>,
        #[arg(long = "no-trunc", help = "Show full IDs and commands")]
        no_trunc: bool,
        #[arg(long, help = "Ignored (compatibility only)")]
        orphans: Option<bool>,
        services: Vec<String>,
    },
    #[command(about = "Read service logs")]
    Logs {
        #[arg(short = 'f', long, help = "Stream new log entries")]
        follow: bool,
        #[arg(short = 'n', long, help = "Show the last N lines or all")]
        tail: Option<String>,
        #[arg(short = 't', long, help = "Show timestamps")]
        timestamps: bool,
        #[arg(long = "no-log-prefix", help = "Omit container names")]
        no_log_prefix: bool,
        #[arg(long = "no-color", help = "Ignored (compatibility only)")]
        no_color: bool,
        #[arg(long, help = "Start at RFC 3339 time or 10m ago")]
        since: Option<String>,
        #[arg(long, help = "End at RFC 3339 time or 5m ago")]
        until: Option<String>,
        #[arg(long, help = "Select a replica by number")]
        index: Option<usize>,
        services: Vec<String>,
    },
    #[command(about = "Run a command in a running service container")]
    Exec {
        #[arg(short = 'd', long, help = "Run in the background")]
        detach: bool,
        #[arg(short = 'T', long = "no-TTY", help = "Disable terminal allocation")]
        no_tty: bool,
        #[arg(short = 'u', long, help = "Run as USER[:GROUP]")]
        user: Option<String>,
        #[arg(short = 'w', long, help = "Set the working directory")]
        workdir: Option<String>,
        #[arg(short = 'e', long = "env", help = "Set KEY=VALUE")]
        env: Vec<String>,
        #[arg(long, help = "Grant extended host privileges")]
        privileged: bool,
        #[arg(long, help = "Select a replica by number")]
        index: Option<usize>,
        service: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
    #[command(about = "Start a one-off service container")]
    Run {
        #[arg(short = 'd', long)]
        detach: bool,
        #[arg(long)]
        rm: bool,
        #[arg(short = 'T', long = "no-TTY")]
        no_tty: bool,
        #[arg(short = 'i', long, default_value_t = true, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
        interactive: bool,
        #[arg(short = 'e', long = "env")]
        env: Vec<String>,
        #[arg(long)]
        entrypoint: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(short = 'u', long)]
        user: Option<String>,
        #[arg(short = 'w', long)]
        workdir: Option<String>,
        #[arg(short = 'v', long = "volume")]
        volume: Vec<String>,
        #[arg(short = 'p', long = "publish")]
        publish: Vec<String>,
        #[arg(short = 'l', long = "label")]
        label: Vec<String>,
        #[arg(short = 'P', long = "service-ports")]
        service_ports: bool,
        #[arg(long = "use-aliases")]
        use_aliases: bool,
        #[arg(long = "no-deps")]
        no_deps: bool,
        #[arg(long)]
        build: bool,
        #[arg(long)]
        pull: Option<String>,
        #[arg(long = "quiet-pull")]
        quiet_pull: bool,
        #[arg(long = "remove-orphans")]
        remove_orphans: bool,
        service: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    #[command(about = "Validate and display the resolved configuration")]
    Config {
        #[arg(long, help = "List service names")]
        services: bool,
        #[arg(long, help = "List volume names")]
        volumes: bool,
        #[arg(long, help = "List network names")]
        networks: bool,
        #[arg(long, help = "List image names")]
        images: bool,
        #[arg(long, help = "List profiles")]
        profiles: bool,
        #[arg(short = 'q', long, help = "Validate without printing the model")]
        quiet: bool,
        #[arg(long, help = "Choose yaml or json")]
        format: Option<String>,
        #[arg(long, help = "Hash named services or '*' for all")]
        hash: Option<String>,
        #[arg(short = 'o', long, help = "Write the result to a file")]
        output: Option<String>,
        #[arg(long = "no-interpolate", help = "Ignored (compatibility only)")]
        no_interpolate: bool,
        #[arg(long = "resolve-image-digests", help = "Ignored (compatibility only)")]
        resolve_image_digests: bool,
        services_filter: Vec<String>,
    },
    #[command(about = "List running service processes")]
    Top {
        services: Vec<String>,
    },
    #[command(about = "Show the host port mapped to a service port")]
    Port {
        #[arg(long, default_value = "tcp")]
        protocol: String,
        #[arg(long)]
        index: Option<usize>,
        service: String,
        private_port: String,
    },
    #[command(about = "List images used by services")]
    Images {
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(long)]
        format: Option<String>,
        services: Vec<String>,
    },
    #[command(about = "List Compose projects")]
    Ls {
        #[arg(short = 'a', long)]
        all: bool,
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        filter: Vec<String>,
    },
    #[command(about = "Show the Compose version")]
    Version {
        #[arg(long)]
        short: bool,
        #[arg(short = 'f', long)]
        format: Option<String>,
    },
    #[command(about = "Download service images")]
    Pull {
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(long = "ignore-pull-failures")]
        ignore_pull_failures: bool,
        #[arg(long = "include-deps")]
        include_deps: bool,
        services: Vec<String>,
    },
    #[command(about = "Build service images")]
    Build {
        #[arg(long = "no-cache")]
        no_cache: bool,
        #[arg(long)]
        pull: bool,
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(long = "build-arg")]
        build_arg: Vec<String>,
        services: Vec<String>,
    },
    #[command(about = "Wait for service containers to stop")]
    Wait {
        #[arg(long = "down-project")]
        down_project: bool,
        services: Vec<String>,
    },
    /// Copy files/folders between a service container and the local filesystem
    Cp {
        /// Include containers created by the run command
        #[arg(long)]
        all: bool,
        /// Archive mode (copy all uid/gid information)
        #[arg(short = 'a', long)]
        archive: bool,
        /// Always follow symbol link in SRC_PATH
        #[arg(short = 'L', long = "follow-link")]
        follow_link: bool,
        /// Index of the container if service has multiple replicas
        #[arg(long)]
        index: Option<usize>,
        #[arg(value_name = "SERVICE:SRC_PATH|SRC_PATH|-")]
        source: String,
        #[arg(value_name = "DEST_PATH|-|SERVICE:DEST_PATH")]
        destination: String,
    },
    /// Scale services
    Scale {
        /// Don't start linked services
        #[arg(long = "no-deps")]
        no_deps: bool,
        #[arg(required = true, value_name = "SERVICE=REPLICAS")]
        services: Vec<String>,
    },
    /// Display a live stream of container(s) resource usage statistics
    Stats {
        /// Show all containers (default shows just running)
        #[arg(short = 'a', long)]
        all: bool,
        #[arg(long)]
        format: Option<String>,
        /// Disable streaming stats and only pull the first result
        #[arg(long = "no-stream")]
        no_stream: bool,
        /// Do not truncate output
        #[arg(long = "no-trunc")]
        no_trunc: bool,
        service: Option<String>,
    },
    /// Receive real time events from containers
    Events {
        /// Output events as a stream of json objects
        #[arg(long)]
        json: bool,
        /// Show all events created since timestamp
        #[arg(long)]
        since: Option<String>,
        /// Stream events until this timestamp
        #[arg(long)]
        until: Option<String>,
        services: Vec<String>,
    },
    /// Push service images
    Push {
        /// Push what it can and ignores images with push failures
        #[arg(long = "ignore-push-failures")]
        ignore_push_failures: bool,
        /// Also push images of services declared as dependencies
        #[arg(long = "include-deps")]
        include_deps: bool,
        /// Push without printing progress information
        #[arg(short = 'q', long)]
        quiet: bool,
        services: Vec<String>,
    },
    /// Export a service container's filesystem as a tar archive
    Export {
        /// index of the container if service has multiple replicas
        #[arg(long)]
        index: Option<usize>,
        /// Write to a file, instead of STDOUT
        #[arg(short = 'o', long)]
        output: Option<String>,
        service: String,
    },
    /// Create a new image from a service container's changes
    Commit {
        /// Author (e.g., "John Hannibal Smith <hannibal@a-team.com>")
        #[arg(short = 'a', long)]
        author: Option<String>,
        /// Apply Dockerfile instruction to the created image
        #[arg(short = 'c', long)]
        change: Vec<String>,
        /// index of the container if service has multiple replicas.
        #[arg(long)]
        index: Option<usize>,
        /// Commit message
        #[arg(short = 'm', long)]
        message: Option<String>,
        /// Pause container during commit
        #[arg(short = 'p', long, default_value_t = true, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
        pause: bool,
        service: String,
        #[arg(value_name = "REPOSITORY[:TAG]")]
        reference: Option<String>,
    },
    /// List volumes
    Volumes {
        /// Format output using a custom template: 'table', 'table TEMPLATE', 'json' or 'TEMPLATE'
        #[arg(long, default_value = "table")]
        format: String,
        /// Only display volume names
        #[arg(short = 'q', long)]
        quiet: bool,
        services: Vec<String>,
    },
    /// Watch build context for service and rebuild/refresh containers when files are updated
    Watch {
        /// Do not build & start services before watching
        #[arg(long = "no-up")]
        no_up: bool,
        /// Prune dangling images on rebuild
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
        prune: bool,
        /// hide build output
        #[arg(long)]
        quiet: bool,
        services: Vec<String>,
    },
    /// Attach local standard input, output, and error streams to a service's running container
    Attach {
        /// index of the container if service has multiple replicas
        #[arg(long)]
        index: Option<usize>,
        /// Do not attach STDIN
        #[arg(long = "no-stdin")]
        no_stdin: bool,
        /// Proxy all received signals to the process
        #[arg(long = "sig-proxy", default_value_t = true, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
        sig_proxy: bool,
        /// Override the key sequence for detaching from a container
        #[arg(long = "detach-keys")]
        detach_keys: Option<String>,
        service: String,
    },
}

struct Api;

struct Response {
    status: u16,
    body: Box<dyn BufRead + Send>,
}

struct Chunked<R: BufRead> {
    inner: R,
    left: usize,
    done: bool,
}

impl<R: BufRead> Read for Chunked<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        if self.left == 0 {
            let mut line = String::new();
            self.inner.read_line(&mut line)?;
            if line.trim().is_empty() {
                line.clear();
                self.inner.read_line(&mut line)?;
            }
            self.left = usize::from_str_radix(line.trim(), 16).unwrap_or(0);
            if self.left == 0 {
                self.done = true;
                return Ok(0);
            }
        }
        let want = buf.len().min(self.left);
        let n = self.inner.read(&mut buf[..want])?;
        self.left -= n;
        Ok(n)
    }
}

impl Api {
    fn send(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Response> {
        let payload = body.map(|b| b.to_string());
        self.send_bytes(method, path, payload.as_ref().map(|p| ("application/json", p.as_bytes())))
    }

    fn send_bytes(&self, method: &str, path: &str, body: Option<(&str, &[u8])>) -> Result<Response> {
        let mut s = api::connect_in_process()?;
        let mut head = format!("{} {} HTTP/1.1\r\nHost: compose\r\nConnection: close\r\n", method, path);
        if let Some((kind, payload)) = body {
            head.push_str(&format!("Content-Type: {}\r\nContent-Length: {}\r\n", kind, payload.len()));
        }
        head.push_str("\r\n");
        s.write_all(head.as_bytes())?;
        s.write_all(body.map(|b| b.1).unwrap_or_default())?;
        let mut r = BufReader::new(s);
        let mut status = String::new();
        r.read_line(&mut status)?;
        let code: u16 = status.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or_else(|| anyhow!("bad API response: {:?}", status))?;
        let (mut chunked, mut length) = (false, None);
        loop {
            let mut line = String::new();
            if r.read_line(&mut line)? == 0 || line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") {
                    chunked = true;
                } else if k.eq_ignore_ascii_case("content-length") {
                    length = v.trim().parse::<u64>().ok();
                }
            }
        }
        let body: Box<dyn BufRead + Send> = if chunked {
            Box::new(BufReader::new(Chunked { inner: r, left: 0, done: false }))
        } else if let Some(n) = length {
            Box::new(BufReader::new(r.take(n)))
        } else {
            Box::new(r)
        };
        Ok(Response { status: code, body })
    }

    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        Self::decode(self.send(method, path, body)?)
    }

    fn put_archive(&self, path: &str, tar: &[u8]) -> Result<Value> {
        Self::decode(self.send_bytes("PUT", path, Some(("application/x-tar", tar)))?)
    }

    fn decode(mut resp: Response) -> Result<Value> {
        let mut text = String::new();
        resp.body.read_to_string(&mut text)?;
        let v: Value = if text.trim().is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(Value::String(text.clone())) };
        if resp.status >= 400 {
            let msg = v["message"].as_str().map(String::from).unwrap_or_else(|| text.trim().to_string());
            return Err(ApiError { status: resp.status, message: msg }.into());
        }
        Ok(v)
    }

    fn get(&self, path: &str) -> Result<Value> {
        self.call("GET", path, None)
    }

    fn post(&self, path: &str, body: Option<&Value>) -> Result<Value> {
        self.call("POST", path, body)
    }
}

#[derive(Debug)]
struct ApiError {
    status: u16,
    message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

fn not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<ApiError>().map(|a| a.status == 404).unwrap_or(false)
}

fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn label_filter(labels: &[String]) -> String {
    let m: Map<String, Value> = labels.iter().map(|l| (l.clone(), Value::Bool(true))).collect();
    enc(&json!({ "label": m }).to_string())
}

pub fn parse_dotenv(text: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Result<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map(str::trim_start).unwrap_or(line);
        let (k, v) = match line.split_once('=') {
            Some((k, v)) => (k.trim().to_string(), v.trim().to_string()),
            None => {
                if let Some(v) = lookup(line) {
                    out.push((line.to_string(), v));
                }
                continue;
            }
        };
        let value = if let Some(inner) = v.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
            let known: HashMap<String, String> = out.iter().cloned().collect();
            let unescaped = inner.replace("\\n", "\n").replace("\\\"", "\"");
            interpolate(&unescaped, &|n| lookup(n).or_else(|| known.get(n).cloned()))?
        } else if let Some(inner) = v.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')) {
            inner.to_string()
        } else {
            let v = match v.find(" #") {
                Some(i) => v[..i].trim_end().to_string(),
                None => v,
            };
            let known: HashMap<String, String> = out.iter().cloned().collect();
            interpolate(&v, &|n| lookup(n).or_else(|| known.get(n).cloned()))?
        };
        out.retain(|(x, _)| *x != k);
        out.push((k, value));
    }
    Ok(out)
}

pub fn interpolate(s: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Result<String> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c != '$' {
            out.push(c);
            i += 1;
            continue;
        }
        match chars.get(i + 1) {
            Some('$') => {
                out.push('$');
                i += 2;
            }
            Some('{') => {
                let mut depth = 1;
                let mut j = i + 2;
                while j < chars.len() && depth > 0 {
                    match chars[j] {
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                if depth != 0 {
                    bail!("Invalid template: {:?}", s);
                }
                let expr: String = chars[i + 2..j - 1].iter().collect();
                let name_end = expr.find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_')).unwrap_or(expr.len());
                let (name, rest) = expr.split_at(name_end);
                if name.is_empty() {
                    bail!("Invalid template: {:?}", s);
                }
                let val = lookup(name);
                let set_nonempty = val.as_deref().map(|v| !v.is_empty()).unwrap_or(false);
                let v = if let Some(d) = rest.strip_prefix(":-") {
                    if set_nonempty { val.unwrap_or_default() } else { interpolate(d, lookup)? }
                } else if let Some(d) = rest.strip_prefix('-') {
                    match val {
                        Some(v) => v,
                        None => interpolate(d, lookup)?,
                    }
                } else if let Some(m) = rest.strip_prefix(":?") {
                    if set_nonempty { val.unwrap_or_default() } else { bail!("required variable {} is missing a value: {}", name, m) }
                } else if let Some(m) = rest.strip_prefix('?') {
                    match val {
                        Some(v) => v,
                        None => bail!("required variable {} is missing a value: {}", name, m),
                    }
                } else if let Some(a) = rest.strip_prefix(":+") {
                    if set_nonempty { interpolate(a, lookup)? } else { String::new() }
                } else if let Some(a) = rest.strip_prefix('+') {
                    if val.is_some() { interpolate(a, lookup)? } else { String::new() }
                } else if rest.is_empty() {
                    val.unwrap_or_default()
                } else {
                    bail!("Invalid template: {:?}", s);
                };
                out.push_str(&v);
                i = j;
            }
            Some(n) if n.is_ascii_alphabetic() || *n == '_' => {
                let mut j = i + 1;
                while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
                let name: String = chars[i + 1..j].iter().collect();
                out.push_str(&lookup(&name).unwrap_or_default());
                i = j;
            }
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }
    Ok(out)
}

pub fn normalize_project_name(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-').collect::<String>().trim_start_matches(['_', '-']).to_string()
}

struct Project {
    name: String,
    dir: PathBuf,
    files: Vec<PathBuf>,
    env: BTreeMap<String, String>,
    doc: Value,
    profiles: Vec<String>,
    model: crate::compose_load::Model,
}

#[derive(Debug)]
struct ExitCode(i32, String);

impl std::fmt::Display for ExitCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}

impl std::error::Error for ExitCode {}

fn find_files(start: &Path) -> Option<Vec<PathBuf>> {
    let mut dir = Some(start.to_path_buf());
    while let Some(d) = dir {
        if let Some(f) = FILE_NAMES.iter().map(|n| d.join(n)).find(|p| p.is_file()) {
            let mut files = vec![f];
            if let Some(o) = OVERRIDE_NAMES.iter().map(|n| d.join(n)).find(|p| p.is_file()) {
                files.push(o);
            }
            return Some(files);
        }
        dir = d.parent().map(Path::to_path_buf);
    }
    None
}

fn absolute(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().map(|c| c.join(p)).unwrap_or_else(|_| p.to_path_buf())
    }
}

fn clean(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn name_from_files(files: &[PathBuf], env: &BTreeMap<String, String>) -> Result<String> {
    let mut name = String::new();
    for f in files {
        let text = std::fs::read(f).map_err(|e| anyhow!("failed to read file {:?}: open {}: {}", f.display().to_string(), f.display(), if e.kind() == std::io::ErrorKind::NotFound { "no such file or directory".to_string() } else { e.to_string() }))?;
        for (doc, _) in crate::compose_yaml::load_documents(&text)? {
            if let Some(n) = doc.get("name").filter(|n| !n.is_null()).map(crate::compose_model::go_sprint).filter(|n| !n.is_empty()) {
                name = n;
            }
        }
    }
    let name = interpolate(&name, &|n| env.get(n).cloned()).map_err(|e| anyhow!("error while interpolating name: {}", e))?;
    Ok(normalize_project_name(&name))
}

impl Project {
    fn load(a: &ComposeArgs) -> Result<Project> {
        let cwd = std::env::current_dir()?;
        let os_env: BTreeMap<String, String> = std::env::vars().collect();
        let mut files: Vec<PathBuf> = a.file.iter().map(|f| clean(&absolute(Path::new(f)))).collect();
        if files.is_empty() {
            if let Some(cf) = os_env.get("COMPOSE_FILE").filter(|v| !v.is_empty()) {
                let sep = os_env.get("COMPOSE_PATH_SEPARATOR").cloned().unwrap_or_else(|| ":".into());
                files = cf.split(sep.as_str()).map(|f| clean(&absolute(Path::new(f)))).collect();
            }
        }
        let base = a.project_directory.as_deref().map(|d| clean(&absolute(Path::new(d))));
        if files.is_empty() {
            files = find_files(base.as_deref().unwrap_or(&cwd)).ok_or_else(|| ExitCode(14, "no configuration file provided: not found".into()))?;
        }
        let dir = base.unwrap_or_else(|| files[0].parent().map(Path::to_path_buf).unwrap_or(cwd.clone()));
        let env_files: Vec<PathBuf> = if a.env_file.is_empty() { vec![dir.join(".env")] } else { a.env_file.iter().map(|f| absolute(Path::new(f))).collect() };
        let mut dotenv: BTreeMap<String, String> = BTreeMap::new();
        for ef in &env_files {
            match std::fs::read_to_string(ef) {
                Ok(text) => {
                    let known = dotenv.clone();
                    let os = os_env.clone();
                    for (k, v) in parse_dotenv(&text, &|n| os.get(n).cloned().or_else(|| known.get(n).cloned()))? {
                        dotenv.insert(k, v);
                    }
                }
                Err(_) if a.env_file.is_empty() => {}
                Err(e) => bail!("Couldn't find env file: {}: {}", ef.display(), e),
            }
        }
        let mut env = dotenv;
        env.extend(os_env);
        let explicit = a.project_name.clone().or_else(|| env.get("COMPOSE_PROJECT_NAME").filter(|v| !v.is_empty()).cloned());
        let mut profiles = a.profile.clone();
        if profiles.is_empty() {
            if let Some(p) = env.get("COMPOSE_PROFILES") {
                profiles = p.split(',').filter(|s| !s.is_empty()).map(String::from).collect();
            }
        }
        Project::open(files, dir, env, explicit, profiles).map_err(|e| match e.downcast::<ExitCode>() {
            Ok(code) => code.into(),
            Err(e) => ExitCode(15, format!("{:#}", e)).into(),
        })
    }

    fn open(files: Vec<PathBuf>, dir: PathBuf, mut env: BTreeMap<String, String>, explicit: Option<String>, profiles: Vec<String>) -> Result<Project> {
        let name = match explicit {
            Some(n) if normalize_project_name(&n) != n => bail!("invalid project name {:?}: must consist only of lowercase alphanumeric characters, hyphens, and underscores as well as start with a letter or number", n),
            Some(n) => n,
            None => {
                let from_files = name_from_files(&files, &env)?;
                if from_files.is_empty() {
                    normalize_project_name(&dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())
                } else {
                    from_files
                }
            }
        };
        env.insert("COMPOSE_PROJECT_NAME".into(), name.clone());
        let paths: Vec<String> = files.iter().map(|f| f.display().to_string()).collect();
        let model = crate::compose_load::load(&paths, &dir.display().to_string(), &env, &name, &profiles)?;
        if name.is_empty() {
            bail!("project name must not be empty");
        }
        let doc = model.runtime_doc()?;
        Ok(Project { name, dir, files, env, doc, profiles, model })
    }

    fn services(&self) -> &Map<String, Value> {
        static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
        self.doc["services"].as_object().unwrap_or_else(|| EMPTY.get_or_init(Map::new))
    }

    fn service(&self, name: &str) -> Result<&Value> {
        self.services().get(name).ok_or_else(|| anyhow!("no such service: {}", name))
    }

    fn active(&self, name: &str) -> bool {
        let s = &self.services()[name];
        match s["profiles"].as_array() {
            Some(p) if !p.is_empty() => self.profiles.iter().any(|x| x == "*" || p.iter().any(|y| y.as_str() == Some(x.as_str()))),
            _ => true,
        }
    }

    fn deps(&self, name: &str) -> Vec<(String, String, bool, bool)> {
        let mut out: Vec<(String, String, bool, bool)> = self.services()[name]["depends_on"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(d, c)| (d.clone(), c["condition"].as_str().unwrap_or("service_started").to_string(), c["restart"].as_bool().unwrap_or(false), c["required"].as_bool().unwrap_or(true)))
            .collect();
        out.sort();
        out
    }

    fn select(&self, requested: &[String], with_deps: bool) -> Result<Vec<String>> {
        for r in requested {
            self.service(r)?;
        }
        let mut chosen: BTreeSet<String> = if requested.is_empty() { self.services().keys().filter(|n| self.active(n)).cloned().collect() } else { requested.iter().cloned().collect() };
        if with_deps {
            let mut stack: Vec<String> = chosen.iter().cloned().collect();
            while let Some(s) = stack.pop() {
                for (d, _, _, required) in self.deps(&s) {
                    if self.services().contains_key(&d) {
                        if chosen.insert(d.clone()) {
                            stack.push(d);
                        }
                    } else if required {
                        bail!("service {:?} depends on undefined service {:?}: invalid compose project", s, d);
                    }
                }
            }
        }
        self.order(&chosen)
    }

    fn order(&self, set: &BTreeSet<String>) -> Result<Vec<String>> {
        let mut out: Vec<String> = Vec::new();
        let mut visiting = BTreeSet::new();
        fn visit(p: &Project, n: &str, set: &BTreeSet<String>, out: &mut Vec<String>, visiting: &mut BTreeSet<String>) -> Result<()> {
            if out.iter().any(|x| x == n) {
                return Ok(());
            }
            if !visiting.insert(n.to_string()) {
                bail!("dependency cycle detected: {}", n);
            }
            for (d, ..) in p.deps(n) {
                if set.contains(&d) {
                    visit(p, &d, set, out, visiting)?;
                }
            }
            out.push(n.to_string());
            Ok(())
        }
        for n in set {
            visit(self, n, set, &mut out, &mut visiting)?;
        }
        Ok(out)
    }

    /// `order` (dependencies first, as from `order`) split into levels: a
    /// service is one level above the highest of its dependencies in `order`.
    /// Services in one level do not depend on each other, so they can be
    /// handled concurrently, level by level (in reverse to stop).
    fn levels(&self, order: &[String]) -> Vec<Vec<String>> {
        let mut level: HashMap<&str, usize> = HashMap::new();
        let mut out: Vec<Vec<String>> = Vec::new();
        for s in order {
            let l = self.deps(s).iter().filter_map(|(d, ..)| level.get(d.as_str()).map(|x| x + 1)).max().unwrap_or(0);
            level.insert(s, l);
            if out.len() <= l {
                out.resize(l + 1, Vec::new());
            }
            out[l].push(s.clone());
        }
        out
    }

    fn scale(&self, name: &str, overrides: &HashMap<String, usize>) -> usize {
        if let Some(n) = overrides.get(name) {
            return *n;
        }
        let s = &self.services()[name];
        s["scale"].as_u64().or_else(|| s["deploy"]["replicas"].as_u64()).map(|n| n as usize).unwrap_or(1)
    }

    fn container_name(&self, service: &str, n: usize) -> String {
        match self.services()[service]["container_name"].as_str() {
            Some(c) => c.to_string(),
            None => format!("{}-{}-{}", self.name, service, n),
        }
    }

    fn image(&self, service: &str) -> String {
        let s = &self.services()[service];
        s["image"].as_str().map(String::from).unwrap_or_else(|| format!("{}-{}", self.name, service))
    }

    fn network_name(&self, key: &str) -> String {
        let n = &self.doc["networks"][key];
        if let Some(name) = n["name"].as_str() {
            return name.to_string();
        }
        if n["external"].as_bool() == Some(true) {
            return key.to_string();
        }
        format!("{}_{}", self.name, key)
    }

    fn volume_name(&self, key: &str) -> String {
        let v = &self.doc["volumes"][key];
        if let Some(name) = v["name"].as_str() {
            return name.to_string();
        }
        if v["external"].as_bool() == Some(true) {
            return key.to_string();
        }
        format!("{}_{}", self.name, key)
    }

    fn service_networks(&self, service: &str) -> Vec<(String, Value)> {
        let s = &self.services()[service];
        if s["network_mode"].is_string() {
            return Vec::new();
        }
        let mut out: Vec<(String, Value)> = match &s["networks"] {
            Value::Array(a) => a.iter().filter_map(Value::as_str).map(|n| (n.to_string(), Value::Null)).collect(),
            Value::Object(m) => m.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            _ => vec![("default".to_string(), Value::Null)],
        };
        out.sort_by(|a, b| b.1["priority"].as_i64().unwrap_or(0).cmp(&a.1["priority"].as_i64().unwrap_or(0)).then(a.0.cmp(&b.0)));
        out
    }

    fn config_files_label(&self) -> String {
        self.files.iter().map(|f| f.display().to_string()).collect::<Vec<_>>().join(",")
    }

    fn lookup_env(&self, name: &str) -> Option<String> {
        self.env.get(name).cloned()
    }

    fn resolve_path(&self, p: &str) -> String {
        if let Some(rest) = p.strip_prefix("~/") {
            return format!("{}/{}", std::env::var("HOME").unwrap_or_default(), rest);
        }
        if p == "~" {
            return std::env::var("HOME").unwrap_or_default();
        }
        clean(&self.dir.join(p)).display().to_string()
    }
}

pub fn shell_split(s: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                have = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(x) => cur.push(x),
                        None => bail!("invalid command line string"),
                    }
                }
            }
            '"' => {
                have = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(x @ ('"' | '\\' | '$' | '`')) => cur.push(x),
                            Some(x) => {
                                cur.push('\\');
                                cur.push(x);
                            }
                            None => bail!("invalid command line string"),
                        },
                        Some(x) => cur.push(x),
                        None => bail!("invalid command line string"),
                    }
                }
            }
            '\\' => {
                have = true;
                if let Some(x) = chars.next() {
                    cur.push(x);
                }
            }
            c if c.is_whitespace() => {
                if have {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            c => {
                have = true;
                cur.push(c);
            }
        }
    }
    if have {
        out.push(cur);
    }
    Ok(out)
}

fn command(v: &Value) -> Result<Option<Vec<String>>> {
    Ok(match v {
        Value::String(s) => Some(shell_split(s)?),
        Value::Array(a) => Some(a.iter().map(scalar).collect()),
        _ => None,
    })
}

fn scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn duration_ns(v: &Value) -> Result<i64> {
    match v {
        Value::Number(n) => Ok(n.as_i64().unwrap_or(0) * 1_000_000_000),
        Value::String(s) => crate::compose_model::parse_go_duration(s),
        _ => Ok(0),
    }
}

fn bytes(v: &Value) -> Result<i64> {
    match v {
        Value::Number(n) => Ok(n.as_i64().unwrap_or(0)),
        Value::String(s) => util::parse_bytes(s),
        _ => Ok(0),
    }
}

fn kv_list(v: &Value, sep: char) -> Vec<(String, Option<String>)> {
    match v {
        Value::Object(m) => m.iter().map(|(k, v)| (k.clone(), if v.is_null() { None } else { Some(scalar(v)) })).collect(),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                let s = scalar(x);
                match s.split_once(sep) {
                    Some((k, v)) => (k.to_string(), Some(v.to_string())),
                    None => (s, None),
                }
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn str_list(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().map(scalar).collect(),
        _ => Vec::new(),
    }
}

fn service_env(p: &Project, s: &Value) -> Result<BTreeMap<String, String>> {
    let mut env = BTreeMap::new();
    let files: Vec<(String, bool)> = match &s["env_file"] {
        Value::String(f) => vec![(f.clone(), true)],
        Value::Array(a) => a.iter().map(|x| match x {
            Value::String(f) => (f.clone(), true),
            o => (scalar(&o["path"]), o["required"].as_bool().unwrap_or(true)),
        }).collect(),
        _ => Vec::new(),
    };
    for (f, required) in files {
        let path = p.resolve_path(&f);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                for (k, v) in parse_dotenv(&text, &|n| p.lookup_env(n))? {
                    env.insert(k, v);
                }
            }
            Err(_) if !required => {}
            Err(_) => bail!("env file {} not found: stat {}: no such file or directory", path, path),
        }
    }
    for (k, v) in kv_list(&s["environment"], '=') {
        match v {
            Some(v) => {
                env.insert(k, v);
            }
            None => {
                if let Some(v) = p.lookup_env(&k) {
                    env.insert(k, v);
                } else {
                    env.remove(&k);
                }
            }
        }
    }
    Ok(env)
}

#[derive(Debug, Clone, PartialEq)]
struct PortSpec {
    host_ip: String,
    published: String,
    target: u16,
    protocol: String,
}

fn port_range(s: &str) -> Result<Vec<u16>> {
    match s.split_once('-') {
        Some((a, b)) => {
            let (a, b): (u16, u16) = (a.parse()?, b.parse()?);
            Ok((a..=b).collect())
        }
        None => Ok(vec![s.parse().with_context(|| format!("invalid port {:?}", s))?]),
    }
}

fn parse_ports(v: &Value) -> Result<Vec<PortSpec>> {
    let mut out = Vec::new();
    for item in v.as_array().into_iter().flatten() {
        if item.is_object() {
            out.push(PortSpec {
                host_ip: scalar(&item["host_ip"]),
                published: scalar(&item["published"]),
                target: item["target"].as_u64().or_else(|| item["target"].as_str().and_then(|t| t.parse().ok())).ok_or_else(|| anyhow!("port target is required"))? as u16,
                protocol: item["protocol"].as_str().unwrap_or("tcp").to_string(),
            });
            continue;
        }
        let spec = scalar(item);
        let (spec, proto) = match spec.rsplit_once('/') {
            Some((a, b)) => (a.to_string(), b.to_string()),
            None => (spec.clone(), "tcp".to_string()),
        };
        let (ip, rest) = if let Some(r) = spec.strip_prefix('[') {
            let (ip, r) = r.split_once("]:").ok_or_else(|| anyhow!("invalid port {:?}", spec))?;
            (ip.to_string(), r.to_string())
        } else {
            let parts: Vec<&str> = spec.split(':').collect();
            if parts.len() == 3 {
                (parts[0].to_string(), format!("{}:{}", parts[1], parts[2]))
            } else {
                (String::new(), spec.clone())
            }
        };
        let (published, target) = match rest.split_once(':') {
            Some((h, c)) => (h.to_string(), c.to_string()),
            None => (String::new(), rest),
        };
        let targets = port_range(&target)?;
        let hosts = if published.is_empty() { vec![] } else if published.contains('-') && targets.len() > 1 { port_range(&published)?.iter().map(|p| p.to_string()).collect() } else { vec![published.clone()] };
        for (i, t) in targets.iter().enumerate() {
            out.push(PortSpec { host_ip: ip.clone(), published: hosts.get(i).or(hosts.first()).cloned().unwrap_or_default(), target: *t, protocol: proto.clone() });
        }
    }
    Ok(out)
}

fn is_path(src: &str) -> bool {
    src.starts_with('/') || src.starts_with('.') || src.starts_with('~') || src.contains('/')
}

fn mounts_for(p: &Project, s: &Value) -> Result<(Vec<String>, Vec<Value>)> {
    let mut binds = Vec::new();
    let mut mounts = Vec::new();
    for v in s["volumes"].as_array().into_iter().flatten() {
        if v["type"] == "bind" && v["bind"]["create_host_path"].as_bool() == Some(true) {
            let opts: Vec<&str> = [v["read_only"].as_bool().unwrap_or(false).then_some("ro"), v["bind"]["selinux"].as_str(), v["bind"]["propagation"].as_str()].into_iter().flatten().collect();
            let src = scalar(&v["source"]);
            let dst = scalar(&v["target"]);
            binds.push(if opts.is_empty() { format!("{}:{}", src, dst) } else { format!("{}:{}:{}", src, dst, opts.join(",")) });
            continue;
        }
        let kind = v["type"].as_str().unwrap_or("volume");
        let target = scalar(&v["target"]);
        let mut m = json!({"Type": kind, "Target": target});
        if v["read_only"].as_bool() == Some(true) {
            m["ReadOnly"] = json!(true);
        }
        match kind {
            "bind" => {
                m["Source"] = json!(scalar(&v["source"]));
                let mut bo = Map::new();
                if let Some(pr) = v["bind"]["propagation"].as_str() {
                    bo.insert("Propagation".into(), json!(pr));
                }
                if v["bind"]["create_host_path"].as_bool() != Some(false) {
                    bo.insert("CreateMountpoint".into(), json!(true));
                }
                m["BindOptions"] = Value::Object(bo);
            }
            "volume" => {
                let src = scalar(&v["source"]);
                if !src.is_empty() {
                    m["Source"] = json!(p.volume_name(&src));
                }
                let mut vo = json!({});
                if v["volume"]["nocopy"].as_bool() == Some(true) {
                    vo["NoCopy"] = json!(true);
                }
                if let Some(sub) = v["volume"]["subpath"].as_str() {
                    vo["Subpath"] = json!(sub);
                }
                m["VolumeOptions"] = vo;
            }
            "tmpfs" => {
                let mut to = json!({});
                if !v["tmpfs"]["size"].is_null() {
                    to["SizeBytes"] = json!(bytes(&v["tmpfs"]["size"])?);
                }
                if let Some(mode) = v["tmpfs"]["mode"].as_u64() {
                    to["Mode"] = json!(mode);
                }
                m["TmpfsOptions"] = to;
            }
            _ => {
                m["Source"] = json!(scalar(&v["source"]));
            }
        }
        mounts.push(m);
    }
    for (kind, base) in [("secrets", "/run/secrets/"), ("configs", "/")] {
        for item in s[kind].as_array().into_iter().flatten() {
            let (src, target) = match item {
                Value::String(n) => (n.clone(), format!("{}{}", base, n)),
                o => {
                    let src = scalar(&o["source"]);
                    let t = o["target"].as_str().map(|t| if t.starts_with('/') { t.to_string() } else { format!("{}{}", base, t) }).unwrap_or_else(|| format!("{}{}", base, src));
                    (src, t)
                }
            };
            let def = &p.doc[kind][&src];
            if kind == "secrets" && def["environment"].is_string() {
                continue;
            }
            let file = def["file"].as_str().ok_or_else(|| anyhow!("{} {:?} must be a file for local projects", &kind[..kind.len() - 1], src))?;
            mounts.push(json!({"Type": "bind", "Source": p.resolve_path(file), "Target": target, "ReadOnly": true, "BindOptions": {"CreateMountpoint": true}}));
        }
    }
    Ok((binds, mounts))
}

struct SecretFile {
    target: String,
    mode: u32,
    uid: Option<u64>,
    gid: Option<u64>,
    content: String,
}

impl SecretFile {
    fn archive(&self) -> Result<Vec<u8>> {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(self.content.len() as u64);
        header.set_mode(self.mode);
        header.set_uid(self.uid.unwrap_or(0));
        header.set_gid(self.gid.unwrap_or(0));
        header.set_mtime(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs());
        let mut builder = tar::Builder::new(Vec::new());
        builder.append_data(&mut header, self.target.trim_start_matches('/'), self.content.as_bytes())?;
        Ok(builder.into_inner()?)
    }
}

fn file_mode(v: &Value) -> Result<u32> {
    let parsed = match v {
        Value::Null => Some(0o444),
        Value::Number(n) => n.as_u64().and_then(|n| u32::try_from(n).ok()),
        Value::String(s) => match s.strip_prefix("0o").or_else(|| s.strip_prefix('0').filter(|r| !r.is_empty())) {
            Some(octal) => u32::from_str_radix(octal, 8).ok(),
            None => s.parse().ok(),
        },
        _ => None,
    };
    parsed.ok_or_else(|| anyhow!("invalid file mode: {}", scalar(v)))
}

fn environment_secrets(p: &Project, s: &Value) -> Result<Vec<SecretFile>> {
    let mut out = Vec::new();
    for item in s["secrets"].as_array().into_iter().flatten() {
        let source = item.as_str().map(String::from).unwrap_or_else(|| scalar(&item["source"]));
        let def = &p.doc["secrets"][&source];
        let Some(variable) = def["environment"].as_str() else {
            continue;
        };
        let target = match scalar(&item["target"]) {
            t if t.is_empty() => format!("/run/secrets/{}", source),
            t if t.starts_with('/') => t,
            t => format!("/run/secrets/{}", t),
        };
        let content = p.lookup_env(variable).ok_or_else(|| {
            let name = def["name"].as_str().map(String::from).unwrap_or_else(|| format!("{}_{}", p.name, source));
            anyhow!("environment variable {:?} required by file {:?} is not set", variable, name)
        })?;
        let id = |key: &str| -> Result<Option<u64>> {
            match scalar(&item[key]) {
                v if v.is_empty() => Ok(None),
                v => Ok(Some(v.parse().with_context(|| format!("invalid {}: {:?}", key, v))?)),
            }
        };
        out.push(SecretFile { mode: file_mode(&item["mode"])?, uid: id("uid")?, gid: id("gid")?, target, content });
    }
    Ok(out)
}

fn device_request(v: &Value, path: &str, implied: Option<&str>) -> Result<Value> {
    let (count, ids) = (&v["count"], &v["device_ids"]);
    if !count.is_null() && !ids.is_null() {
        bail!("{}: \"count\" and \"device_ids\" attributes are exclusive", path);
    }
    let count = match count {
        Value::Null if ids.is_null() => -1,
        Value::Null => 0,
        Value::String(s) if s.eq_ignore_ascii_case("all") => -1,
        other => scalar(other).parse::<i64>().map_err(|_| anyhow!("invalid value {:?}, the only value allowed is 'all' or a number", scalar(other)))?,
    };
    let mut capabilities = v["capabilities"].as_array().map(|a| a.iter().map(scalar).collect::<Vec<_>>());
    if let Some(c) = implied {
        capabilities.get_or_insert_with(Vec::new).push(c.to_string());
    }
    let options: BTreeMap<String, String> = kv_list(&v["options"], '=').into_iter().map(|(k, v)| (k, v.unwrap_or_default())).collect();
    Ok(json!({
        "Driver": scalar(&v["driver"]),
        "Count": count,
        "DeviceIDs": ids.as_array().map(|a| a.iter().map(scalar).collect::<Vec<_>>()),
        "Capabilities": [capabilities],
        "Options": if options.is_empty() { Value::Null } else { json!(options) },
    }))
}

fn device_requests(service: &str, s: &Value) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    let path = format!("services.{}.deploy.resources.reservations.devices.[]", service);
    for d in s["deploy"]["resources"]["reservations"]["devices"].as_array().into_iter().flatten() {
        out.push(device_request(d, &path, None)?);
    }
    if !s["gpus"].is_null() {
        let gpus = s["gpus"].as_array().ok_or_else(|| anyhow!("services.{}.gpus must be a list", service))?;
        let path = format!("services.{}.gpus.[]", service);
        for d in gpus {
            out.push(device_request(d, &path, Some("gpu"))?);
        }
    }
    Ok(out)
}

fn hook_exec(hook: &Value, attached: bool) -> Result<Value> {
    let env: Vec<String> = kv_list(&hook["environment"], '=').into_iter().map(|(k, v)| match v {
        Some(v) => format!("{}={}", k, v),
        None => k,
    }).collect();
    Ok(json!({
        "User": scalar(&hook["user"]),
        "Privileged": scalar(&hook["privileged"]) == "true",
        "Env": env,
        "WorkingDir": scalar(&hook["working_dir"]),
        "Cmd": command(&hook["command"])?,
        "AttachStdout": attached,
        "AttachStderr": attached,
        "Detach": !attached,
    }))
}

fn demux_lines(mut stream: impl Read, mut line: impl FnMut(&str)) -> Result<()> {
    let mut pending: Vec<u8> = Vec::new();
    let mut header = [0u8; 8];
    loop {
        match stream.read_exact(&mut header) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
        let size = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        (&mut stream).take(u64::from(size)).read_to_end(&mut pending)?;
        while let Some(end) = pending.iter().position(|b| *b == b'\n') {
            let rest = pending.split_off(end + 1);
            line(&String::from_utf8_lossy(&pending[..end]));
            pending = rest;
        }
    }
    if !pending.is_empty() {
        line(&String::from_utf8_lossy(&pending));
    }
    Ok(())
}

fn healthcheck(v: &Value) -> Result<Option<Value>> {
    if v.is_null() {
        return Ok(None);
    }
    if v["disable"].as_bool() == Some(true) {
        return Ok(Some(json!({"Test": ["NONE"]})));
    }
    let test: Vec<String> = match &v["test"] {
        Value::String(s) => vec!["CMD-SHELL".into(), s.clone()],
        Value::Array(a) => a.iter().map(scalar).collect(),
        _ => Vec::new(),
    };
    let mut h = json!({"Test": test});
    for (k, key) in [("interval", "Interval"), ("timeout", "Timeout"), ("start_period", "StartPeriod"), ("start_interval", "StartInterval")] {
        if !v[k].is_null() {
            h[key] = json!(duration_ns(&v[k])?);
        }
    }
    if let Some(r) = v["retries"].as_u64() {
        h["Retries"] = json!(r);
    }
    Ok(Some(h))
}

fn restart_policy(v: &Value) -> Value {
    let s = scalar(v);
    let (name, count) = match s.split_once(':') {
        Some((n, c)) => (n.to_string(), c.parse::<i64>().unwrap_or(0)),
        None => (s, 0),
    };
    let name = if name == "no" { String::new() } else { name };
    json!({"Name": name, "MaximumRetryCount": count})
}

fn config_hash(v: &Value) -> String {
    hex::encode(Sha256::digest(v.to_string().as_bytes()))
}

struct Compose {
    p: Project,
    api: Api,
    out: Mutex<()>,
    hook_prefix_width: AtomicUsize,
}

#[derive(Clone)]
struct Ctr {
    id: String,
    name: String,
    service: String,
    number: usize,
    state: String,
    hash: String,
    oneoff: bool,
    summary: Value,
}

impl Ctr {
    fn from(v: &Value) -> Ctr {
        let l = &v["Labels"];
        Ctr {
            id: scalar(&v["Id"]),
            name: v["Names"][0].as_str().unwrap_or_default().trim_start_matches('/').to_string(),
            service: scalar(&l[L_SERVICE]),
            number: l[L_NUMBER].as_str().and_then(|n| n.parse().ok()).unwrap_or(0),
            state: scalar(&v["State"]),
            hash: scalar(&l[L_HASH]),
            oneoff: l[L_ONEOFF].as_str() == Some("True"),
            summary: v.clone(),
        }
    }

    fn running(&self) -> bool {
        self.state == "running" || self.state == "restarting"
    }
}

impl Compose {
    fn progress(&self, kind: &str, name: &str, status: &str) {
        let _g = self.out.lock().unwrap();
        let shown = if kind == "Volume" && status.starts_with("Creat") { format!("{:?}", name) } else { name.to_string() };
        if kind.is_empty() {
            eprintln!(" {}  {}", shown, status);
        } else {
            eprintln!(" {} {}  {}", kind, shown, status);
        }
    }

    fn containers(&self, all: bool, oneoff: Option<bool>) -> Result<Vec<Ctr>> {
        let mut labels = vec![format!("{}={}", L_PROJECT, self.p.name)];
        if let Some(o) = oneoff {
            labels.push(format!("{}={}", L_ONEOFF, if o { "True" } else { "False" }));
        }
        let v = self.api.get(&format!("/containers/json?all={}&filters={}", if all { 1 } else { 0 }, label_filter(&labels)))?;
        let mut out: Vec<Ctr> = v.as_array().into_iter().flatten().map(Ctr::from).collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    fn service_containers(&self, service: &str, all: bool) -> Result<Vec<Ctr>> {
        let mut v: Vec<Ctr> = self.containers(all, Some(false))?.into_iter().filter(|c| c.service == service).collect();
        v.sort_by_key(|c| c.number);
        Ok(v)
    }

    fn image_id(&self, image: &str) -> Result<Option<String>> {
        match self.api.get(&format!("/images/{}/json", enc(image))) {
            Ok(v) => Ok(v["Id"].as_str().map(String::from)),
            Err(e) if not_found(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn pull(&self, service: &str, image: &str, quiet: bool) -> Result<()> {
        if !quiet {
            self.progress("", service, "Pulling");
        }
        let (repo, tag) = match image.rfind(':') {
            Some(i) if !image[i..].contains('/') && !image.contains('@') => (&image[..i], &image[i + 1..]),
            _ => (image, if image.contains('@') { "" } else { "latest" }),
        };
        let mut path = format!("/images/create?fromImage={}", enc(repo));
        if !tag.is_empty() {
            path.push_str(&format!("&tag={}", enc(tag)));
        }
        if let Some(pl) = self.p.services()[service]["platform"].as_str() {
            path.push_str(&format!("&platform={}", enc(pl)));
        }
        let mut resp = self.api.send("POST", &path, None)?;
        let mut text = String::new();
        resp.body.read_to_string(&mut text)?;
        for line in text.lines() {
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                if let Some(e) = v["error"].as_str().or_else(|| v["errorDetail"]["message"].as_str()) {
                    bail!("{}", e);
                }
            }
        }
        if resp.status >= 400 {
            let v: Value = serde_json::from_str(&text).unwrap_or_default();
            bail!("{}", v["message"].as_str().unwrap_or(text.trim()));
        }
        if !quiet {
            self.progress("", service, "Pulled");
        }
        Ok(())
    }

    fn build(&self, service: &str, no_cache: bool, pull: bool, quiet: bool, extra_args: &[String]) -> Result<()> {
        let s = &self.p.services()[service];
        let b = &s["build"];
        let context = scalar(&b["context"]);
        let dockerfile = b["dockerfile"].as_str().map(String::from);
        let mut args: Vec<String> = kv_list(&b["args"], '=').into_iter().filter_map(|(k, v)| v.or_else(|| self.p.lookup_env(&k)).map(|v| format!("{}={}", k, v))).collect();
        args.extend(extra_args.iter().cloned());
        let mut labels: Vec<String> = kv_list(&b["labels"], '=').into_iter().map(|(k, v)| format!("{}={}", k, v.unwrap_or_default())).collect();
        labels.sort();
        let mut tags = vec![self.p.image(service)];
        tags.extend(str_list(&b["tags"]));
        let opts = crate::build::BuildOpts {
            tags,
            attest_names: Vec::new(),
            provenance: None,
            sbom: None,
            dockerfile: dockerfile.map(|d| if Path::new(&d).is_absolute() { d } else { format!("{}/{}", context, d) }),
            build_args: args,
            no_cache: no_cache || b["no_cache"].as_bool() == Some(true),
            quiet: true,
            target: b["target"].as_str().map(String::from),
            labels,
            platform: s["platform"].as_str().map(String::from),
            pull: pull || b["pull"].as_bool() == Some(true),
            context,
            secrets: Vec::new(),
            ssh: Vec::new(),
            session: None,
            named_contexts: Vec::new(),
            extra_hosts: kv_list(&b["extra_hosts"], '=').into_iter().map(|(k, v)| format!("{}:{}", k, v.unwrap_or_default())).collect(),
        };
        if !quiet {
            self.progress("Service", service, "Building");
        }
        let sink: Box<dyn Write> = if quiet { Box::new(std::io::sink()) } else { Box::new(std::io::stderr()) };
        crate::build::build_with_output(&opts, sink).map_err(|e| anyhow!("failed to solve: {:#}", e))?;
        if !quiet {
            self.progress("Service", service, "Built");
        }
        Ok(())
    }

    fn ensure_image(&self, service: &str, build: bool, no_build: bool, pull_policy: Option<&str>, quiet: bool) -> Result<String> {
        let s = &self.p.services()[service];
        let image = self.p.image(service);
        let policy = pull_policy.map(String::from).or_else(|| s["pull_policy"].as_str().map(String::from)).unwrap_or_else(|| "missing".into());
        let has_build = !s["build"].is_null();
        let existing = self.image_id(&image)?;
        if has_build && !no_build && (build || policy == "build" || (existing.is_none() && s["image"].is_null())) {
            self.build(service, false, false, quiet, &[])?;
        } else if policy == "always" || (existing.is_none() && policy != "never") {
            match self.pull(service, &image, quiet) {
                Ok(()) => {}
                Err(e) if has_build && !no_build => {
                    let _ = e;
                    self.build(service, false, false, quiet, &[])?;
                }
                Err(e) => return Err(e),
            }
        }
        self.image_id(&image)?.ok_or_else(|| anyhow!("No such image: {}", image))
    }

    fn ensure_networks(&self, services: &[String]) -> Result<()> {
        let mut keys: BTreeSet<String> = BTreeSet::new();
        for s in services {
            for (k, _) in self.p.service_networks(s) {
                keys.insert(k);
            }
        }
        for key in keys {
            let def = self.p.doc["networks"][&key].clone();
            if !def.is_null() && !def.is_object() {
                continue;
            }
            if key != "default" && self.p.doc["networks"].get(&key).is_none() {
                bail!("service network {:?} is not declared", key);
            }
            let name = self.p.network_name(&key);
            if def["external"].as_bool() == Some(true) {
                if let Err(e) = self.api.get(&format!("/networks/{}", enc(&name))) {
                    if not_found(&e) {
                        bail!("network {} declared as external, but could not be found", name);
                    }
                    return Err(e);
                }
                continue;
            }
            match self.api.get(&format!("/networks/{}", enc(&name))) {
                Ok(_) => continue,
                Err(e) if !not_found(&e) => return Err(e),
                Err(_) => {}
            }
            let mut labels: Map<String, Value> = kv_list(&def["labels"], '=').into_iter().map(|(k, v)| (k, json!(v.unwrap_or_default()))).collect();
            labels.insert(L_HASH.into(), json!(config_hash(&def)));
            labels.insert(L_NETWORK.into(), json!(key));
            labels.insert(L_PROJECT.into(), json!(self.p.name));
            labels.insert(L_VERSION.into(), json!(COMPOSE_VERSION));
            let ipam = if def["ipam"].as_object().is_some_and(|m| !m.is_empty()) {
                let cfg: Vec<Value> = def["ipam"]["config"].as_array().into_iter().flatten().map(|c| {
                    let mut o = json!({"Subnet": scalar(&c["subnet"])});
                    for (k, key) in [("gateway", "Gateway"), ("ip_range", "IPRange")] {
                        if let Some(v) = c[k].as_str() {
                            o[key] = json!(v);
                        }
                    }
                    if c["aux_addresses"].is_object() {
                        o["AuxiliaryAddresses"] = c["aux_addresses"].clone();
                    }
                    o
                }).collect();
                json!({"Driver": def["ipam"]["driver"].as_str().unwrap_or("default"), "Config": cfg, "Options": def["ipam"]["options"].clone()})
            } else {
                Value::Null
            };
            let body = json!({
                "Name": name,
                "Driver": def["driver"].as_str().unwrap_or(""),
                "Internal": def["internal"].as_bool().unwrap_or(false),
                "Attachable": def["attachable"].as_bool().unwrap_or(false),
                "EnableIPv6": def["enable_ipv6"].as_bool(),
                "Options": def["driver_opts"].clone(),
                "IPAM": ipam,
                "Labels": labels,
            });
            self.progress("Network", &name, "Creating");
            self.api.post("/networks/create", Some(&body)).map_err(|e| anyhow!("failed to create network {}: {}", name, e))?;
            self.progress("Network", &name, "Created");
        }
        Ok(())
    }

    fn ensure_volumes(&self, services: &[String]) -> Result<()> {
        let mut keys: BTreeSet<String> = BTreeSet::new();
        for s in services {
            for v in self.p.services()[s]["volumes"].as_array().into_iter().flatten() {
                let src = if v["type"] == "volume" { scalar(&v["source"]) } else { String::new() };
                if !src.is_empty() {
                    if self.p.doc["volumes"].get(&src).is_none() {
                        bail!("service {:?} refers to undefined volume {}: invalid compose project", s, src);
                    }
                    keys.insert(src);
                }
            }
        }
        for key in keys {
            let def = self.p.doc["volumes"][&key].clone();
            let name = self.p.volume_name(&key);
            if def["external"].as_bool() == Some(true) {
                if let Err(e) = self.api.get(&format!("/volumes/{}", enc(&name))) {
                    if not_found(&e) {
                        bail!("external volume {:?} not found", name);
                    }
                    return Err(e);
                }
                continue;
            }
            match self.api.get(&format!("/volumes/{}", enc(&name))) {
                Ok(_) => continue,
                Err(e) if !not_found(&e) => return Err(e),
                Err(_) => {}
            }
            let mut labels: Map<String, Value> = kv_list(&def["labels"], '=').into_iter().map(|(k, v)| (k, json!(v.unwrap_or_default()))).collect();
            labels.insert(L_HASH.into(), json!(config_hash(&def)));
            labels.insert(L_PROJECT.into(), json!(self.p.name));
            labels.insert(L_VERSION.into(), json!(COMPOSE_VERSION));
            labels.insert(L_VOLUME.into(), json!(key));
            let body = json!({"Name": name, "Driver": def["driver"].as_str().unwrap_or("local"), "DriverOpts": def["driver_opts"].clone(), "Labels": labels});
            self.progress("Volume", &name, "Creating");
            self.api.post("/volumes/create", Some(&body))?;
            self.progress("Volume", &name, "Created");
        }
        Ok(())
    }
}

struct Oneoff {
    cmd: Option<Vec<String>>,
    entrypoint: Option<Vec<String>>,
    env: Vec<String>,
    user: Option<String>,
    workdir: Option<String>,
    volumes: Vec<String>,
    publish: Vec<String>,
    labels: Vec<String>,
    service_ports: bool,
    use_aliases: bool,
    tty: bool,
    interactive: bool,
    slug: String,
}

impl Compose {
    fn find_service_container(&self, svc: &str) -> Result<String> {
        let c = self.service_containers(svc, true)?.into_iter().next().ok_or_else(|| anyhow!("service {:?} has no container", svc))?;
        Ok(c.id)
    }

    fn create_body(&self, service: &str, number: usize, image_id: &str, oneoff: Option<&Oneoff>) -> Result<(Value, String)> {
        let p = &self.p;
        let s = &p.services()[service];
        let hash = config_hash(s);
        let mut labels: BTreeMap<String, String> = kv_list(&s["labels"], '=').into_iter().map(|(k, v)| (k, v.unwrap_or_default())).collect();
        let deps: Vec<String> = p.deps(service).iter().map(|(d, c, r, _)| format!("{}:{}:{}", d, c, r)).collect();
        labels.insert(L_HASH.into(), hash.clone());
        labels.insert(L_NUMBER.into(), number.to_string());
        labels.insert(L_DEPENDS.into(), deps.join(","));
        labels.insert(L_IMAGE.into(), image_id.to_string());
        labels.insert(L_ONEOFF.into(), if oneoff.is_some() { "True" } else { "False" }.into());
        labels.insert(L_PROJECT.into(), p.name.clone());
        labels.insert(L_FILES.into(), p.config_files_label());
        labels.insert(L_WORKDIR.into(), p.dir.display().to_string());
        labels.insert(L_SERVICE.into(), service.to_string());
        labels.insert(L_VERSION.into(), COMPOSE_VERSION.into());
        let mut env: Vec<String> = service_env(p, s)?.into_iter().map(|(k, v)| format!("{}={}", k, v)).collect();
        let mut cmd = command(&s["command"])?;
        let mut entrypoint = command(&s["entrypoint"])?;
        let mut user = s["user"].as_str().map(String::from);
        let mut workdir = s["working_dir"].as_str().map(String::from);
        let (mut binds, mounts) = mounts_for(p, s)?;
        let mut ports = parse_ports(&s["ports"])?;
        let mut tty = s["tty"].as_bool().unwrap_or(false);
        let mut stdin_open = s["stdin_open"].as_bool().unwrap_or(false);
        if let Some(o) = oneoff {
            labels.insert(L_SLUG.into(), o.slug.clone());
            for l in &o.labels {
                let (k, v) = l.split_once('=').unwrap_or((l, ""));
                labels.insert(k.to_string(), v.to_string());
            }
            if o.cmd.is_some() {
                cmd = o.cmd.clone();
            }
            if o.entrypoint.is_some() {
                entrypoint = o.entrypoint.clone();
            }
            for e in &o.env {
                let k = e.split('=').next().unwrap_or(e);
                env.retain(|x| x.split('=').next() != Some(k));
                if e.contains('=') {
                    env.push(e.clone());
                } else if let Some(v) = p.lookup_env(e) {
                    env.push(format!("{}={}", e, v));
                }
            }
            if o.user.is_some() {
                user = o.user.clone();
            }
            if o.workdir.is_some() {
                workdir = o.workdir.clone();
            }
            for v in &o.volumes {
                let mut parts = v.splitn(2, ':');
                let src = parts.next().unwrap_or_default();
                let rest = parts.next();
                match rest {
                    Some(r) if is_path(src) => binds.push(format!("{}:{}", p.resolve_path(src), r)),
                    _ => binds.push(v.clone()),
                }
            }
            if !o.service_ports {
                ports.clear();
            }
            ports.extend(parse_ports(&Value::Array(o.publish.iter().map(|x| json!(x)).collect()))?);
            tty = o.tty;
            stdin_open = o.interactive;
        }
        let mut exposed = Map::new();
        let mut bindings: Map<String, Value> = Map::new();
        for e in str_list(&s["expose"]) {
            let k = if e.contains('/') { e.clone() } else { format!("{}/tcp", e) };
            exposed.insert(k, json!({}));
        }
        for pt in &ports {
            let k = format!("{}/{}", pt.target, pt.protocol);
            exposed.insert(k.clone(), json!({}));
            let arr = bindings.entry(k).or_insert_with(|| json!([]));
            arr.as_array_mut().unwrap().push(json!({"HostIp": pt.host_ip, "HostPort": pt.published}));
        }
        let mut tmpfs = Map::new();
        for t in str_list(&s["tmpfs"]) {
            let (path, opts) = t.split_once(':').unwrap_or((&t, ""));
            tmpfs.insert(path.to_string(), json!(opts));
        }
        let ulimits: Vec<Value> = s["ulimits"].as_object().into_iter().flatten().map(|(k, v)| match v {
            Value::Object(o) => json!({"Name": k, "Soft": o["soft"].as_i64().unwrap_or(0), "Hard": o["hard"].as_i64().unwrap_or(0)}),
            n => json!({"Name": k, "Soft": n.as_i64().unwrap_or(0), "Hard": n.as_i64().unwrap_or(0)}),
        }).collect();
        let sysctls: Map<String, Value> = kv_list(&s["sysctls"], '=').into_iter().map(|(k, v)| (k, json!(v.unwrap_or_default()))).collect();
        let extra_hosts: Vec<String> = match &s["extra_hosts"] {
            Value::Object(m) => m.iter().flat_map(|(k, v)| str_list(v).into_iter().map(move |ip| format!("{}:{}", k, ip))).collect(),
            other => str_list(other).into_iter().map(|h| match h.split_once('=') {
                Some((a, b)) => format!("{}:{}", a, b),
                None => h,
            }).collect(),
        };
        let devices: Vec<Value> = s["devices"].as_array().into_iter().flatten().map(|d| json!({"PathOnHost": scalar(&d["source"]), "PathInContainer": scalar(&d["target"]), "CgroupPermissions": d["permissions"].as_str().unwrap_or("rwm")})).collect();
        let device_requests = device_requests(service, s)?;
        let limits = &s["deploy"]["resources"]["limits"];
        let reservations = &s["deploy"]["resources"]["reservations"];
        let nano_cpus = match s["cpus"].as_f64().or_else(|| s["cpus"].as_str().and_then(|c| c.parse().ok())).or_else(|| limits["cpus"].as_f64().or_else(|| limits["cpus"].as_str().and_then(|c| c.parse().ok()))) {
            Some(c) => (c * 1e9) as i64,
            None => 0,
        };
        let memory = if !s["mem_limit"].is_null() { bytes(&s["mem_limit"])? } else { bytes(&limits["memory"])? };
        let mem_reservation = if !s["mem_reservation"].is_null() { bytes(&s["mem_reservation"])? } else { bytes(&reservations["memory"])? };
        let network_mode = match s["network_mode"].as_str() {
            Some(m) if m.starts_with("service:") => format!("container:{}", self.find_service_container(&m["service:".len()..])?),
            Some(m) => m.to_string(),
            None => p.service_networks(service).first().map(|(k, _)| p.network_name(k)).unwrap_or_default(),
        };
        let links: Vec<String> = str_list(&s["links"]).into_iter().map(|l| {
            let (svc, alias) = l.split_once(':').unwrap_or((&l, &l));
            format!("{}:{}", p.container_name(svc, 1), alias)
        }).chain(str_list(&s["external_links"]).into_iter().map(|l| if l.contains(':') { l } else { format!("{}:{}", l, l) })).collect();
        let mut volumes_from = Vec::new();
        for vf in str_list(&s["volumes_from"]) {
            if let Some(c) = vf.strip_prefix("container:") {
                volumes_from.push(c.to_string());
            } else {
                let (svc, mode) = vf.split_once(':').map(|(a, b)| (a.to_string(), Some(b.to_string()))).unwrap_or((vf.clone(), None));
                let id = self.find_service_container(&svc)?;
                volumes_from.push(match mode {
                    Some(m) => format!("{}:{}", id, m),
                    None => id,
                });
            }
        }
        let log_config = if s["logging"].is_object() {
            json!({"Type": scalar(&s["logging"]["driver"]), "Config": s["logging"]["options"].clone()})
        } else {
            json!({"Type": "", "Config": null})
        };
        let name = match oneoff {
            Some(_) => String::new(),
            None => p.container_name(service, number),
        };
        let mut endpoints = Map::new();
        if let Some((key, cfg)) = p.service_networks(service).first() {
            let mut aliases: Vec<String> = Vec::new();
            if oneoff.is_none() || oneoff.map(|o| o.use_aliases).unwrap_or(false) {
                if !name.is_empty() {
                    aliases.push(name.clone());
                }
                aliases.push(service.to_string());
            }
            aliases.extend(str_list(&cfg["aliases"]));
            let mut ep = json!({"Aliases": aliases});
            let mut ipam = Map::new();
            if let Some(ip) = cfg["ipv4_address"].as_str() {
                ipam.insert("IPv4Address".into(), json!(ip));
            }
            if let Some(ip) = cfg["ipv6_address"].as_str() {
                ipam.insert("IPv6Address".into(), json!(ip));
            }
            if !ipam.is_empty() {
                ep["IPAMConfig"] = Value::Object(ipam);
            }
            if let Some(m) = cfg["mac_address"].as_str() {
                ep["MacAddress"] = json!(m);
            }
            endpoints.insert(p.network_name(key), ep);
        }
        let stop_timeout = if s["stop_grace_period"].is_null() { Value::Null } else { json!(duration_ns(&s["stop_grace_period"])? / 1_000_000_000) };
        let body = json!({
            "Hostname": s["hostname"].as_str().unwrap_or(""),
            "Domainname": s["domainname"].as_str().unwrap_or(""),
            "User": user.unwrap_or_default(),
            "AttachStdin": stdin_open && oneoff.is_some(),
            "AttachStdout": true,
            "AttachStderr": true,
            "ExposedPorts": exposed,
            "Tty": tty,
            "OpenStdin": stdin_open,
            "StdinOnce": stdin_open && oneoff.is_some(),
            "Env": env,
            "Cmd": cmd,
            "Healthcheck": healthcheck(&s["healthcheck"])?,
            "Image": p.image(service),
            "WorkingDir": workdir.unwrap_or_default(),
            "Entrypoint": entrypoint,
            "MacAddress": s["mac_address"].as_str().unwrap_or(""),
            "Labels": labels,
            "StopSignal": s["stop_signal"].as_str(),
            "StopTimeout": stop_timeout,
            "HostConfig": {
                "Binds": if binds.is_empty() { Value::Null } else { json!(binds) },
                "LogConfig": log_config,
                "NetworkMode": network_mode,
                "PortBindings": bindings,
                "RestartPolicy": restart_policy(&s["restart"]),
                "AutoRemove": false,
                "VolumesFrom": if volumes_from.is_empty() { Value::Null } else { json!(volumes_from) },
                "CapAdd": s["cap_add"].clone(),
                "CapDrop": s["cap_drop"].clone(),
                "CgroupnsMode": s["cgroup"].as_str().unwrap_or(""),
                "Dns": s["dns"].as_array().cloned().or_else(|| s["dns"].as_str().map(|d| vec![json!(d)])),
                "DnsOptions": s["dns_opt"].clone(),
                "DnsSearch": s["dns_search"].as_array().cloned().or_else(|| s["dns_search"].as_str().map(|d| vec![json!(d)])),
                "ExtraHosts": extra_hosts,
                "GroupAdd": s["group_add"].as_array().map(|a| a.iter().map(scalar).collect::<Vec<_>>()),
                "IpcMode": s["ipc"].as_str().unwrap_or(""),
                "Links": if links.is_empty() { Value::Null } else { json!(links) },
                "OomScoreAdj": s["oom_score_adj"].as_i64().unwrap_or(0),
                "PidMode": s["pid"].as_str().unwrap_or(""),
                "Privileged": s["privileged"].as_bool().unwrap_or(false),
                "ReadonlyRootfs": s["read_only"].as_bool().unwrap_or(false),
                "SecurityOpt": s["security_opt"].clone(),
                "UTSMode": s["uts"].as_str().unwrap_or(""),
                "UsernsMode": s["userns_mode"].as_str().unwrap_or(""),
                "ShmSize": bytes(&s["shm_size"])?,
                "Tmpfs": if tmpfs.is_empty() { Value::Null } else { Value::Object(tmpfs) },
                "Sysctls": if sysctls.is_empty() { Value::Null } else { Value::Object(sysctls) },
                "Runtime": s["runtime"].as_str(),
                "Isolation": s["isolation"].as_str().unwrap_or(""),
                "CpuShares": s["cpu_shares"].as_i64().unwrap_or(0),
                "Memory": memory,
                "MemoryReservation": mem_reservation,
                "MemorySwap": bytes(&s["memswap_limit"])?,
                "NanoCpus": nano_cpus,
                "CgroupParent": s["cgroup_parent"].as_str().unwrap_or(""),
                "CpusetCpus": scalar(&s["cpuset"]),
                "Devices": devices,
                "DeviceRequests": if device_requests.is_empty() { Value::Null } else { json!(device_requests) },
                "PidsLimit": s["pids_limit"].as_i64().or_else(|| limits["pids"].as_i64()),
                "Ulimits": ulimits,
                "OomKillDisable": s["oom_kill_disable"].as_bool().unwrap_or(false),
                "Init": s["init"].as_bool(),
                "Mounts": mounts,
                "Annotations": s["annotations"].clone(),
                "StorageOpt": s["storage_opt"].clone(),
            },
            "NetworkingConfig": {"EndpointsConfig": endpoints},
        });
        Ok((body, hash))
    }

    fn connect_extra_networks(&self, id: &str, service: &str, name: &str) -> Result<()> {
        for (key, cfg) in self.p.service_networks(service).into_iter().skip(1) {
            let mut aliases = vec![name.to_string(), service.to_string()];
            aliases.extend(str_list(&cfg["aliases"]));
            let mut ep = json!({"Aliases": aliases});
            if let Some(ip) = cfg["ipv4_address"].as_str() {
                ep["IPAMConfig"] = json!({"IPv4Address": ip});
            }
            self.api.post(&format!("/networks/{}/connect", enc(&self.p.network_name(&key))), Some(&json!({"Container": id, "EndpointConfig": ep})))?;
        }
        Ok(())
    }

    fn inject_secrets(&self, id: &str, service: &str) -> Result<()> {
        for secret in environment_secrets(&self.p, &self.p.services()[service])? {
            let owner = if secret.uid.is_some() || secret.gid.is_some() { "&copyUIDGID=true" } else { "" };
            self.api.put_archive(&format!("/containers/{}/archive?path=%2F{}", id, owner), &secret.archive()?).map_err(|e| anyhow!("Error response from daemon: {}", e))?;
        }
        Ok(())
    }

    fn hooks(&self, service: &str, kind: &str) -> &[Value] {
        self.p.services().get(service).and_then(|s| s[kind].as_array()).map(Vec::as_slice).unwrap_or_default()
    }

    fn needs_stop(&self, c: &Ctr) -> bool {
        c.running() || (!c.oneoff && !self.hooks(&c.service, "pre_stop").is_empty())
    }

    fn run_hook(&self, id: &str, container: &str, service: &str, hook: &Value, attached: bool) -> Result<()> {
        let daemon = |e: anyhow::Error| anyhow!("Error response from daemon: {}", e);
        let exec = self.api.post(&format!("/containers/{}/exec", id), Some(&hook_exec(hook, attached)?)).map_err(daemon)?;
        let exec = scalar(&exec["Id"]);
        let tty = self.p.services()[service]["tty"].as_bool().unwrap_or(false);
        let start = format!("/exec/{}/start", exec);
        let options = json!({"Detach": !attached, "Tty": tty});
        if attached {
            let response = self.api.send("POST", &start, Some(&options))?;
            if response.status >= 400 {
                Api::decode(response).map_err(daemon)?;
                return Ok(());
            }
            let source = format!("{} ->", short_name(&self.p.name, container));
            self.hook_prefix_width.fetch_max(source.len(), Ordering::SeqCst);
            demux_lines(response.body, |line| {
                let _g = self.out.lock().unwrap();
                println!("{:<w$} | {}", source, line, w = source.len() + 1);
            })?;
        } else if self.api.post(&start, Some(&options)).is_err() {
            return Ok(());
        }
        loop {
            let state = self.api.get(&format!("/exec/{}/json", exec))?;
            if state["Running"].as_bool() != Some(true) {
                return match state["ExitCode"].as_i64() {
                    Some(code) if code != 0 => Err(anyhow!("{} hook exited with status {}", service, code)),
                    _ => Ok(()),
                };
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn create_container(&self, service: &str, number: usize, image_id: &str) -> Result<String> {
        let name = self.p.container_name(service, number);
        let (body, _) = self.create_body(service, number, image_id, None)?;
        self.progress("Container", &name, "Creating");
        let platform = self.p.services()[service]["platform"].as_str().map(|pl| format!("&platform={}", enc(pl))).unwrap_or_default();
        let v = self.api.post(&format!("/containers/create?name={}{}", enc(&name), platform), Some(&body)).map_err(|e| anyhow!("Error response from daemon: {}", e))?;
        let id = scalar(&v["Id"]);
        self.connect_extra_networks(&id, service, &name)?;
        self.inject_secrets(&id, service)?;
        self.progress("Container", &name, "Created");
        Ok(id)
    }

    fn remove_container(&self, c: &Ctr, volumes: bool, quiet: bool) -> Result<()> {
        if !quiet {
            self.progress("Container", &c.name, "Removing");
        }
        self.api.call("DELETE", &format!("/containers/{}?force=1{}", c.id, if volumes { "&v=1" } else { "" }), None)?;
        if !quiet {
            self.progress("Container", &c.name, "Removed");
        }
        Ok(())
    }

    fn stop_container(&self, c: &Ctr, timeout: Option<i64>) -> Result<()> {
        self.progress("Container", &c.name, "Stopping");
        for hook in self.hooks(&c.service, "pre_stop") {
            self.run_hook(&c.id, &c.name, &c.service, hook, false)?;
        }
        let t = timeout.map(|t| format!("?t={}", t)).unwrap_or_default();
        match self.api.post(&format!("/containers/{}/stop{}", c.id, t), None) {
            Ok(_) => {}
            Err(e) if e.downcast_ref::<ApiError>().map(|a| a.status == 304).unwrap_or(false) => {}
            Err(e) => return Err(e),
        }
        self.progress("Container", &c.name, "Stopped");
        Ok(())
    }

    fn inspect(&self, id: &str) -> Result<Value> {
        self.api.get(&format!("/containers/{}/json", id))
    }

    fn wait_condition(&self, dep: &str, condition: &str, required: bool) -> Result<()> {
        let ctrs = self.service_containers(dep, true)?;
        for c in ctrs {
            match condition {
                "service_healthy" => {
                    self.progress("Container", &c.name, "Waiting");
                    loop {
                        let v = self.inspect(&c.id)?;
                        let h = v["State"]["Health"]["Status"].as_str().unwrap_or("");
                        if h == "healthy" {
                            break;
                        }
                        if h.is_empty() {
                            bail!("container {} has no healthcheck configured", c.name);
                        }
                        if h == "unhealthy" || v["State"]["Running"].as_bool() == Some(false) {
                            self.progress("Container", &c.name, "Error");
                            if required {
                                bail!("dependency failed to start: container {} is unhealthy", c.name);
                            }
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    self.progress("Container", &c.name, "Healthy");
                }
                "service_completed_successfully" => {
                    self.progress("Container", &c.name, "Waiting");
                    let v = self.api.post(&format!("/containers/{}/wait", c.id), None)?;
                    let code = v["StatusCode"].as_i64().unwrap_or(0);
                    if code != 0 && required {
                        self.progress("Container", &c.name, "Error");
                        bail!("service {:?} didn't complete successfully: exit {}", dep, code);
                    }
                    self.progress("Container", &c.name, "Exited");
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn start_service(&self, service: &str, only: Option<&BTreeSet<String>>, attached: bool) -> Result<()> {
        for (dep, cond, _, required) in self.p.deps(service) {
            if self.p.services().contains_key(&dep) {
                self.wait_condition(&dep, &cond, required)?;
            }
        }
        for c in self.service_containers(service, true)? {
            if c.running() || only.map(|o| !o.contains(&c.id)).unwrap_or(false) {
                continue;
            }
            self.progress("Container", &c.name, "Starting");
            self.api.post(&format!("/containers/{}/start", c.id), None).map_err(|e| anyhow!("Error response from daemon: {}", e))?;
            for hook in self.hooks(service, "post_start") {
                self.run_hook(&c.id, &c.name, service, hook, attached)?;
            }
            self.progress("Container", &c.name, "Started");
        }
        Ok(())
    }

    fn orphans(&self) -> Result<Vec<Ctr>> {
        let known: BTreeSet<&String> = self.p.services().keys().collect();
        Ok(self.containers(true, Some(false))?.into_iter().filter(|c| !known.contains(&c.service)).collect())
    }

    #[allow(clippy::too_many_arguments)]
    fn converge(&self, services: &[String], scale: &HashMap<String, usize>, build: bool, no_build: bool, force_recreate: bool, no_recreate: bool, remove_orphans: bool, pull: Option<&str>, quiet_pull: bool) -> Result<BTreeSet<String>> {
        let orphans = self.orphans()?;
        if !orphans.is_empty() {
            if remove_orphans {
                for c in &orphans {
                    if self.needs_stop(c) {
                        self.stop_container(c, None)?;
                    }
                    self.remove_container(c, false, false)?;
                }
            } else {
                let names: Vec<String> = orphans.iter().map(|c| c.name.clone()).collect();
                let _g = self.out.lock().unwrap();
                eprintln!("WARN[0000] Found orphan containers ([{}]) for this project. If you removed or renamed this service in your compose file, you can run this command with the --remove-orphans flag to clean it up. ", names.join(" "));
            }
        }
        self.ensure_networks(services)?;
        self.ensure_volumes(services)?;
        let mut touched = BTreeSet::new();
        for svc in services {
            let image_id = self.ensure_image(svc, build, no_build, pull, quiet_pull)?;
            let want = self.p.scale(svc, scale);
            let existing = self.service_containers(svc, true)?;
            let hash = config_hash(&self.p.services()[svc]);
            for c in existing.iter().filter(|c| c.number > want) {
                if self.needs_stop(c) {
                    self.stop_container(c, None)?;
                }
                self.remove_container(c, false, false)?;
            }
            for n in 1..=want {
                match existing.iter().find(|c| c.number == n) {
                    Some(c) => {
                        let image_changed = c.summary["Labels"][L_IMAGE].as_str().map(|i| i != image_id).unwrap_or(false);
                        let stale = force_recreate || ((c.hash != hash || image_changed) && !no_recreate);
                        if stale {
                            self.progress("Container", &c.name, "Recreate");
                            if c.running() {
                                self.api.post(&format!("/containers/{}/stop", c.id), None).ok();
                            }
                            self.api.call("DELETE", &format!("/containers/{}?force=1", c.id), None)?;
                            let (body, _) = self.create_body(svc, n, &image_id, None)?;
                            let name = self.p.container_name(svc, n);
                            let v = self.api.post(&format!("/containers/create?name={}", enc(&name)), Some(&body))?;
                            let id = scalar(&v["Id"]);
                            self.connect_extra_networks(&id, svc, &name)?;
                            self.inject_secrets(&id, svc)?;
                            self.progress("Container", &c.name, "Recreated");
                            touched.insert(id);
                        } else {
                            self.progress("Container", &c.name, if c.running() { "Running" } else { "Created" });
                            touched.insert(c.id.clone());
                        }
                    }
                    None => {
                        let id = self.create_container(svc, n, &image_id)?;
                        touched.insert(id);
                    }
                }
            }
        }
        Ok(touched)
    }
}

fn short_name(project: &str, name: &str) -> String {
    name.strip_prefix(&format!("{}-", project)).unwrap_or(name).to_string()
}

fn ports_text(summary: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    for p in summary["Ports"].as_array().into_iter().flatten() {
        let proto = p["Type"].as_str().unwrap_or("tcp");
        let private = p["PrivatePort"].as_u64().unwrap_or(0);
        match p["PublicPort"].as_u64() {
            Some(public) => {
                let ip = p["IP"].as_str().unwrap_or("");
                let ip = if ip.contains(':') { format!("[{}]", ip) } else { ip.to_string() };
                parts.push(format!("{}:{}->{}/{}", ip, public, private, proto));
            }
            None => parts.push(format!("{}/{}", private, proto)),
        }
    }
    parts.join(", ")
}

fn publishers(summary: &Value) -> Value {
    let mut v: Vec<Value> = summary["Ports"].as_array().into_iter().flatten().map(|p| json!({"URL": p["IP"].as_str().unwrap_or(""), "TargetPort": p["PrivatePort"], "PublishedPort": p["PublicPort"].as_u64().unwrap_or(0), "Protocol": p["Type"]})).collect();
    v.sort_by(|a, b| a["TargetPort"].as_u64().cmp(&b["TargetPort"].as_u64()).then(a["URL"].as_str().cmp(&b["URL"].as_str())));
    Value::Array(v)
}

fn truncate_command(cmd: &str, no_trunc: bool) -> String {
    let c: Vec<char> = cmd.chars().collect();
    if no_trunc || c.len() <= 20 {
        format!("{:?}", cmd)
    } else {
        format!("\"{}…\"", c[..19].iter().collect::<String>())
    }
}

fn ps_row(project: &str, c: &Ctr, no_trunc: bool) -> Value {
    let s = &c.summary;
    let labels: Vec<String> = s["Labels"].as_object().into_iter().flatten().map(|(k, v)| format!("{}={}", k, scalar(v))).collect();
    let created = s["Created"].as_i64().unwrap_or(0);
    let health = {
        let st = s["Status"].as_str().unwrap_or("");
        if st.contains("(healthy)") {
            "healthy"
        } else if st.contains("(unhealthy)") {
            "unhealthy"
        } else if st.contains("(health: starting)") {
            "starting"
        } else {
            ""
        }
    };
    let exit_code = s["Status"].as_str().and_then(|st| st.strip_prefix("Exited (")).and_then(|r| r.split(')').next()).and_then(|n| n.parse::<i64>().ok()).unwrap_or(0);
    let _ = project;
    json!({
        "Command": truncate_command(s["Command"].as_str().unwrap_or(""), no_trunc),
        "CreatedAt": format_created(created),
        "ExitCode": exit_code,
        "Health": health,
        "ID": if no_trunc { c.id.clone() } else { c.id[..12.min(c.id.len())].to_string() },
        "Image": s["Image"],
        "Labels": labels.join(","),
        "LocalVolumes": s["Mounts"].as_array().map(|m| m.iter().filter(|x| x["Type"] == "volume").count()).unwrap_or(0).to_string(),
        "Mounts": s["Mounts"].as_array().into_iter().flatten().map(|m| scalar(if m["Type"] == "volume" { &m["Name"] } else { &m["Source"] })).collect::<Vec<_>>().join(","),
        "Name": c.name,
        "Names": c.name,
        "Networks": s["NetworkSettings"]["Networks"].as_object().map(|n| n.keys().cloned().collect::<Vec<_>>().join(",")).unwrap_or_default(),
        "Ports": ports_text(s),
        "Project": s["Labels"][L_PROJECT],
        "Publishers": publishers(s),
        "RunningFor": util::ago(created as i128 * 1_000_000_000),
        "Service": c.service,
        "Size": "0B",
        "State": c.state,
        "Status": s["Status"],
    })
}

fn format_created(secs: i64) -> String {
    let rfc = util::rfc3339(secs as i128 * 1_000_000_000);
    let (date, rest) = rfc.split_once('T').unwrap_or((&rfc, ""));
    format!("{} {} +0000 UTC", date, rest.trim_end_matches('Z').split('.').next().unwrap_or(""))
}

fn tab20(rows: &[Vec<String>]) -> String {
    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let mut widths = vec![20usize; cols];
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(c.chars().count() + 3);
        }
    }
    let mut out = String::new();
    for r in rows {
        let mut line = String::new();
        for (i, c) in r.iter().enumerate() {
            line.push_str(c);
            if i + 1 < r.len() {
                line.push_str(&" ".repeat(widths[i] - c.chars().count()));
            }
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

fn logs_opts(follow: bool, tail: Option<&str>, timestamps: bool, since: Option<&str>, until: Option<&str>) -> logs::ReadOpts {
    let parse_time = |s: &str| -> Option<i128> {
        if let Some(t) = util::parse_rfc3339(s) {
            return Some(t);
        }
        let d = crate::health::parse_duration(s).ok()? as i128;
        Some(util::now_nanos() - d)
    };
    logs::ReadOpts {
        follow,
        tail: tail.filter(|t| *t != "all").and_then(|t| t.parse().ok()),
        since: since.and_then(parse_time),
        until: until.and_then(parse_time),
        timestamps,
        details: false,
    }
}

fn stream_logs(c: &Container, prefix: String, opts: &logs::ReadOpts, lock: Arc<Mutex<()>>) -> Result<()> {
    let id = c.id.clone();
    let mut pending: Vec<u8> = Vec::new();
    logs::read(
        &c.log_path(),
        opts,
        || Container::load(&id).map(|c| c.running() || c.state.status == "restarting").unwrap_or(false),
        |e, data| {
            pending.extend_from_slice(data);
            while let Some(i) = pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = pending.drain(..=i).collect();
                let _g = lock.lock().unwrap();
                let mut buf = prefix.as_bytes().to_vec();
                buf.extend_from_slice(&line);
                let r = if e.stream == "stderr" { std::io::stderr().write_all(&buf) } else { std::io::stdout().write_all(&buf).and_then(|_| std::io::stdout().flush()) };
                if r.is_err() {
                    return false;
                }
            }
            true
        },
    )?;
    if !pending.is_empty() {
        let _g = lock.lock().unwrap();
        let mut buf = prefix.into_bytes();
        buf.extend_from_slice(&pending);
        buf.push(b'\n');
        let _ = std::io::stdout().write_all(&buf);
    }
    Ok(())
}

fn scale_map(v: &[String]) -> Result<HashMap<String, usize>> {
    v.iter().map(|s| {
        let (k, n) = s.split_once('=').ok_or_else(|| anyhow!("invalid --scale {:?}: expected SERVICE=NUM", s))?;
        Ok((k.to_string(), n.parse().with_context(|| format!("invalid --scale {:?}", s))?))
    }).collect()
}

impl Compose {
    /// The container `index` (1-based, default the first) of a service,
    /// stopped ones too when `stopped`; one-off containers are not picked.
    fn pick_container(&self, service: &str, index: Option<usize>, stopped: bool) -> Result<Ctr> {
        self.p.service(service)?;
        let ctrs = self.service_containers(service, stopped)?;
        let found = match index.filter(|i| *i > 0) {
            Some(i) => ctrs.into_iter().find(|x| x.number == i),
            None => ctrs.into_iter().next(),
        };
        found.ok_or_else(|| match index {
            Some(i) if i > 1 => anyhow!("service {:?} is not running container #{}", service, i),
            _ => anyhow!("service {:?} is not running", service),
        })
    }

    fn selected_containers(&self, services: &[String], all: bool) -> Result<Vec<Ctr>> {
        for s in services {
            self.p.service(s)?;
        }
        Ok(self.containers(all, Some(false))?.into_iter().filter(|c| services.is_empty() || services.contains(&c.service)).collect())
    }

    fn for_each_parallel(&self, ctrs: Vec<Ctr>, f: impl Fn(&Compose, &Ctr) -> Result<()> + Sync) -> Result<()> {
        let errors: Mutex<Vec<String>> = Mutex::new(Vec::new());
        std::thread::scope(|sc| {
            for c in &ctrs {
                let f = &f;
                let errors = &errors;
                sc.spawn(move || {
                    if let Err(e) = f(self, c) {
                        errors.lock().unwrap().push(format!("{:#}", e));
                    }
                });
            }
        });
        let errors = errors.into_inner().unwrap();
        if let Some(e) = errors.first() {
            bail!("{}", e);
        }
        Ok(())
    }

    fn announce_attach(&self, services: &[String]) -> Result<()> {
        let names: Vec<String> = self.selected_containers(services, true)?.iter().map(|c| short_name(&self.p.name, &c.name)).collect();
        println!("Attaching to {}", names.join(", "));
        Ok(())
    }

    fn attach_width(&self, ctrs: &[Ctr]) -> usize {
        let hooks = self.hook_prefix_width.load(Ordering::SeqCst);
        ctrs.iter().map(|c| short_name(&self.p.name, &c.name).len()).fold(hooks, usize::max)
    }

    fn attach_and_wait(&self, services: &[String], no_prefix: bool, abort: bool, exit_code_from: Option<&str>, timeout: Option<i64>) -> Result<i32> {
        let ctrs = self.selected_containers(services, true)?;
        let width = self.attach_width(&ctrs);
        let lock = Arc::new(Mutex::new(()));
        let exits: Arc<Mutex<Vec<(String, String, i64)>>> = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = std::sync::mpsc::channel::<std::result::Result<(String, String, i64), String>>();
        for c in &ctrs {
            let ct = Container::load(&c.id)?;
            let short = short_name(&self.p.name, &c.name);
            let prefix = if no_prefix { String::new() } else { format!("{:<w$} | ", short, w = width + 1) };
            let lock = lock.clone();
            let tx = tx.clone();
            let svc = c.service.clone();
            std::thread::spawn(move || {
                let opts = logs_opts(true, None, false, None, None);
                let _ = stream_logs(&ct, prefix, &opts, lock);
                let result = ops_wait(&ct).map(|code| (short, svc, code)).map_err(|e| format!("{:#}", e));
                let _ = tx.send(result);
            });
        }
        drop(tx);
        INTERRUPTS.store(0, Ordering::SeqCst);
        for s in [libc::SIGINT, libc::SIGTERM] {
            unsafe { libc::signal(s, count_interrupt as *const () as libc::sighandler_t) };
        }
        let mut first: Option<(String, String, i64)> = None;
        let mut remaining = ctrs.len();
        while remaining > 0 {
            let message = match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(message) => message,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if INTERRUPTS.load(Ordering::SeqCst) > 0 => return self.stop_on_interrupt(services, timeout),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => bail!("container wait worker exited without a result"),
            };
            let (short, svc, code) = message.map_err(|e| anyhow!("{}", e))?;
            remaining -= 1;
            {
                let _g = lock.lock().unwrap();
                print!("\r\x1b[K{} exited with code {}\n", short, code);
                let _ = std::io::stdout().flush();
            }
            exits.lock().unwrap().push((short.clone(), svc.clone(), code));
            if first.is_none() {
                first = Some((short, svc, code));
            }
            if abort {
                println!("Aborting on container exit...");
                for c in self.selected_containers(services, true)?.iter().filter(|c| self.needs_stop(c)) {
                    self.stop_container(c, timeout)?;
                }
                break;
            }
        }
        let exits = exits.lock().unwrap().clone();
        if let Some(svc) = exit_code_from {
            return Ok(exits.iter().find(|e| e.1 == svc).map(|e| e.2 as i32).unwrap_or(0));
        }
        if abort {
            return Ok(first.map(|f| f.2 as i32).unwrap_or(0));
        }
        Ok(0)
    }

    /// Ctrl-C or SIGTERM during an attached `up`, as docker compose v2.32.4
    /// handles it (pkg/compose/up.go): the first stops the services' running
    /// containers, a second kills them; the exit status is 130.
    fn stop_on_interrupt(&self, services: &[String], timeout: Option<i64>) -> Result<i32> {
        eprintln!("Gracefully stopping... (press Ctrl+C again to force)");
        let ctrs: Vec<Ctr> = self.selected_containers(services, true)?.into_iter().filter(|c| self.needs_stop(c)).collect();
        let stopped = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|sc| {
            let stopping = sc.spawn(|| {
                let result = self.for_each_parallel(ctrs.clone(), |c, ct| c.stop_container(ct, timeout));
                stopped.store(true, Ordering::SeqCst);
                result
            });
            while !stopped.load(Ordering::SeqCst) {
                if INTERRUPTS.load(Ordering::SeqCst) > 1 {
                    return self.for_each_parallel(ctrs.clone(), |c, ct| match c.api.post(&format!("/containers/{}/kill", ct.id), None) {
                        Err(e) if e.downcast_ref::<ApiError>().map(|a| a.status == 404 || a.status == 409).unwrap_or(false) => Ok(()),
                        other => other.map(|_| ()),
                    });
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            stopping.join().map_err(|_| anyhow!("stop worker panicked"))?
        })?;
        Ok(130)
    }
}

static INTERRUPTS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn count_interrupt(_: libc::c_int) {
    INTERRUPTS.fetch_add(1, Ordering::SeqCst);
}

/// How often failed syncs are retried, and how many times, before the
/// change is dropped (saving the file again retries it).
const WATCH_RETRY_AFTER: Duration = Duration::from_secs(2);
const WATCH_RETRIES: u32 = 3;

impl Compose {
    /// The `develop.watch` rules of the requested services (all active
    /// services when none are named), checked up front.
    fn watch_triggers(&self, services: &[String]) -> Result<Vec<crate::watch::Trigger>> {
        let names = self.p.select(services, false)?;
        let mut out = Vec::new();
        for n in &names {
            out.extend(crate::watch::parse_triggers(n, &self.p.services()[n], &|path| PathBuf::from(self.p.resolve_path(path)))?);
        }
        if out.is_empty() {
            bail!("none of the selected services is configured for watch, consider setting a 'develop' section");
        }
        Ok(out)
    }

    /// `up --watch`: the logs of the services' containers, as `up` shows
    /// them, while a watch session runs; containers a rebuild recreates are
    /// attached as they appear. Runs until the watch session fails.
    fn attach_and_watch(&self, services: &[String], no_prefix: bool, triggers: Vec<crate::watch::Trigger>, quiet: bool, prune: bool) -> Result<i32> {
        let ctrs = self.selected_containers(services, true)?;
        let width = self.attach_width(&ctrs);
        let lock = Arc::new(Mutex::new(()));
        let attach = |c: &Ctr| -> Result<()> {
            let ct = Container::load(&c.id)?;
            let short = short_name(&self.p.name, &c.name);
            let prefix = if no_prefix { String::new() } else { format!("{:<w$} | ", short, w = width.max(short.len()) + 1) };
            let lock = lock.clone();
            std::thread::spawn(move || {
                let opts = logs_opts(true, None, false, None, None);
                let _ = stream_logs(&ct, prefix, &opts, lock.clone());
                if let Ok(code) = ops_wait(&ct) {
                    let _g = lock.lock().unwrap();
                    println!("{} exited with code {}", short, code);
                }
            });
            Ok(())
        };
        for c in &ctrs {
            attach(c)?;
        }
        let (tx, rx) = std::sync::mpsc::channel::<Ctr>();
        let watched: Vec<String> = services.to_vec();
        std::thread::scope(|sc| {
            let session = WatchSession { c: self, triggers, quiet, prune, out: lock.clone(), attach: Some(tx) };
            let h = sc.spawn(move || session.run());
            for c in rx {
                if watched.is_empty() || watched.contains(&c.service) {
                    if let Err(e) = attach(&c) {
                        eprintln!("cannot attach to {}: {:#}", c.name, e);
                    }
                }
            }
            h.join().map_err(|_| anyhow!("watch session panicked"))?
        })?;
        Ok(0)
    }
}

/// A running `compose watch`: applies each batch of file changes to the
/// services whose `develop.watch` rules they fall under.
struct WatchSession<'a> {
    c: &'a Compose,
    triggers: Vec<crate::watch::Trigger>,
    quiet: bool,
    prune: bool,
    out: Arc<Mutex<()>>,
    /// `up --watch`: where containers recreated by a rebuild are announced,
    /// so their logs are followed too.
    attach: Option<std::sync::mpsc::Sender<Ctr>>,
}

impl WatchSession<'_> {
    fn say(&self, msg: &str) {
        let _g = self.out.lock().unwrap();
        println!("{}", msg);
        let _ = std::io::stdout().flush();
    }

    fn run(&self) -> Result<()> {
        let mut w = crate::watch::Watcher::new(&self.triggers)?;
        self.initial_sync(None);
        self.say(&format!("Watch enabled{}", if w.mode == "poll" { " (polling for changes)" } else { "" }));
        let mut retry: BTreeMap<(usize, PathBuf), u32> = BTreeMap::new();
        loop {
            let changed = w.next_batch(&self.triggers, if retry.is_empty() { None } else { Some(WATCH_RETRY_AFTER) })?;
            let mut routed = crate::watch::route(&self.triggers, &changed);
            for (i, p) in retry.keys() {
                routed.entry(*i).or_default().insert(p.clone());
            }
            if routed.is_empty() {
                continue;
            }
            let failed = self.apply(&routed);
            let mut next = BTreeMap::new();
            for key in failed {
                let n = retry.get(&key).copied().unwrap_or(0) + 1;
                if n >= WATCH_RETRIES {
                    self.say(&format!("WARN giving up syncing {} after {} attempts; save it again to retry", key.1.display(), n));
                } else {
                    next.insert(key, n);
                }
            }
            retry = next;
        }
    }

    /// `initial_sync: true` rules: brings running containers up to date with
    /// the host (only files that differ are written). Runs before watching,
    /// for every service, and after a rebuild for the rebuilt `services`:
    /// the new containers hold only what the image copies.
    fn initial_sync(&self, services: Option<&[String]>) {
        for (i, t) in self.triggers.iter().enumerate() {
            if !t.initial_sync || !t.action.syncs() || services.is_some_and(|s| !s.contains(&t.service)) {
                continue;
            }
            let ctrs = match self.c.service_containers(&t.service, false) {
                Ok(c) => c,
                Err(e) => {
                    self.say(&format!("WARN initial sync of service {:?}: {:#}", t.service, e));
                    continue;
                }
            };
            for ct in ctrs {
                let res = self.with_root(&ct, |root| {
                    let diffs = t.initial_differences(root)?;
                    let mut n = 0;
                    for p in &diffs {
                        n += t.sync_into(root, p)?;
                    }
                    Ok(n)
                });
                match res {
                    Ok(0) => {}
                    Ok(n) => self.say(&format!("Initial sync: {} file(s) of {} to service {:?} ({})", n, self.triggers[i].path.display(), t.service, ct.name)),
                    Err(e) => self.say(&format!("WARN initial sync of {} to {} failed: {:#}", t.path.display(), ct.name, e)),
                }
            }
        }
    }

    fn with_root<T>(&self, ct: &Ctr, f: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
        let c = container::find(&ct.id)?;
        if !c.running() {
            bail!("container {} is not running", ct.name);
        }
        f(Path::new(&format!("/proc/{}/root", c.state.pid)))
    }

    /// Applies one batch (rule index → changed host paths). Returns the
    /// sync items that failed, to be retried.
    fn apply(&self, routed: &BTreeMap<usize, BTreeSet<PathBuf>>) -> BTreeSet<(usize, PathBuf)> {
        let mut by_service: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for i in routed.keys() {
            by_service.entry(self.triggers[*i].service.as_str()).or_default().push(*i);
        }
        let mut failed = BTreeSet::new();
        let rebuild: Vec<String> = by_service.iter().filter(|(_, idx)| idx.iter().any(|i| self.triggers[*i].action == crate::watch::Action::Rebuild)).map(|(s, _)| s.to_string()).collect();
        for (svc, idx) in &by_service {
            if rebuild.iter().any(|r| r == svc) {
                // The rebuilt image carries every change; nothing to sync.
                continue;
            }
            failed.extend(self.refresh(svc, idx, routed));
        }
        if !rebuild.is_empty() {
            self.rebuild(&rebuild);
        }
        failed
    }

    /// Sync, restart and exec actions for one service.
    fn refresh(&self, svc: &str, idx: &[usize], routed: &BTreeMap<usize, BTreeSet<PathBuf>>) -> BTreeSet<(usize, PathBuf)> {
        use crate::watch::Action;
        let mut failed = BTreeSet::new();
        let ctrs = match self.c.service_containers(svc, false) {
            Ok(c) => c,
            Err(e) => {
                self.say(&format!("WARN cannot list containers of service {:?}: {:#}", svc, e));
                return idx.iter().filter(|i| self.triggers[**i].action.syncs()).flat_map(|i| routed[i].iter().map(move |p| (*i, p.clone()))).collect();
            }
        };
        let sync_idx: Vec<usize> = idx.iter().copied().filter(|i| self.triggers[*i].action.syncs()).collect();
        let count: usize = sync_idx.iter().map(|i| routed[i].len()).sum();
        if ctrs.is_empty() {
            self.say(&format!("WARN service {:?} has no running container: {} change(s) not applied", svc, routed.iter().filter(|(i, _)| idx.contains(i)).map(|(_, p)| p.len()).sum::<usize>()));
            return failed;
        }
        if count > 0 {
            self.say(&format!("Syncing service {:?} after {} changes were detected", svc, count));
            for ct in &ctrs {
                let res = self.with_root(ct, |root| {
                    let mut errs = Vec::new();
                    for i in &sync_idx {
                        for p in &routed[i] {
                            if let Err(e) = self.triggers[*i].sync_into(root, p) {
                                errs.push((*i, p.clone(), e));
                            }
                        }
                    }
                    Ok(errs)
                });
                match res {
                    Ok(errs) => {
                        for (i, p, e) in errs {
                            self.say(&format!("WARN failed to sync {} to {}: {:#}", p.display(), ct.name, e));
                            failed.insert((i, p));
                        }
                    }
                    Err(e) => {
                        self.say(&format!("WARN failed to sync service {:?} to {}: {:#}", svc, ct.name, e));
                        for i in &sync_idx {
                            failed.extend(routed[i].iter().map(|p| (*i, p.clone())));
                        }
                    }
                }
            }
        }
        if idx.iter().any(|i| matches!(self.triggers[*i].action, Action::SyncRestart | Action::Restart)) {
            self.say(&format!("Restarting service {:?} after changes were detected", svc));
            for ct in &ctrs {
                match self.c.api.post(&format!("/containers/{}/restart", ct.id), None) {
                    Ok(_) => self.say(&format!("{} restarted", ct.name)),
                    Err(e) => self.say(&format!("WARN failed to restart {}: {:#}", ct.name, e)),
                }
            }
        }
        for i in idx.iter().filter(|i| self.triggers[**i].action == Action::SyncExec) {
            let spec = self.triggers[*i].exec.as_ref().expect("sync+exec rule without exec");
            for ct in &ctrs {
                match self.exec(ct, spec) {
                    Ok(0) => {}
                    Ok(code) => self.say(&format!("WARN exec {:?} in {} exited with code {}", spec.command.join(" "), ct.name, code)),
                    Err(e) => self.say(&format!("WARN exec {:?} in {} failed: {:#}", spec.command.join(" "), ct.name, e)),
                }
            }
        }
        failed
    }

    /// Runs a `sync+exec` command in a container, its output prefixed with
    /// the container name; returns the exit code.
    fn exec(&self, ct: &Ctr, spec: &crate::watch::ExecSpec) -> Result<i32> {
        use std::os::fd::FromRawFd;
        let c = container::find(&ct.id)?;
        let opts = exec::ExecOpts { cmd: spec.command.clone(), tty: false, interactive: false, detach: false, env: spec.env.clone(), user: spec.user.clone(), workdir: spec.workdir.clone(), privileged: spec.privileged };
        let p = exec::spawn(&c, &opts, exec::ExecIo::Pipes)?;
        if let Some(fd) = p.stdin_w {
            util::close(fd);
        }
        let short = short_name(&self.c.p.name, &ct.name);
        let mut readers = Vec::new();
        for fd in [p.stdout_r, p.stderr_r].into_iter().flatten() {
            let out = self.out.clone();
            let prefix = format!("{} | ", short);
            readers.push(std::thread::spawn(move || {
                let f = unsafe { std::fs::File::from_raw_fd(fd) };
                for line in BufReader::new(f).lines().map_while(|l| l.ok()) {
                    let _g = out.lock().unwrap();
                    println!("{}{}", prefix, line);
                }
            }));
        }
        let code = exec::reap(p.pid);
        for r in readers {
            let _ = r.join();
        }
        crate::events::container("exec_die", &c, &[("exitCode", &code.to_string())]);
        Ok(code)
    }

    /// Rebuilds the services' images and recreates their containers from
    /// them. A failed build leaves the running containers as they are.
    fn rebuild(&self, services: &[String]) {
        self.say(&format!("Rebuilding service(s) {:?} after changes were detected...", services));
        let mut built = Vec::new();
        for svc in services {
            let image = self.c.p.image(svc);
            let old = self.c.image_id(&image).ok().flatten();
            match self.c.build(svc, false, false, self.quiet, &[]) {
                Ok(()) => built.push((svc.clone(), old)),
                Err(e) => self.say(&format!("WARN failed to rebuild service {:?}: {:#}; its containers keep running the previous image. Fix the error and save a file to retry.", svc, e)),
            }
        }
        if built.is_empty() {
            return;
        }
        let names: Vec<String> = built.iter().map(|b| b.0.clone()).collect();
        // Keep the number of containers each service runs now (it may have
        // been scaled since it was started).
        let mut scale = HashMap::new();
        for s in &names {
            if let Ok(n) = self.c.service_containers(s, true).map(|v| v.len()) {
                if n > 0 {
                    scale.insert(s.clone(), n);
                }
            }
        }
        let res = (|| -> Result<()> {
            let touched = self.c.converge(&names, &scale, false, true, false, false, false, None, true)?;
            for s in &names {
                self.c.start_service(s, Some(&touched), self.attach.is_some())?;
            }
            if let Some(tx) = &self.attach {
                for ct in self.c.selected_containers(&names, false)? {
                    if touched.contains(&ct.id) {
                        let _ = tx.send(ct);
                    }
                }
            }
            Ok(())
        })();
        match res {
            Ok(()) => {
                self.say(&format!("service(s) {:?} successfully built", names));
                self.initial_sync(Some(&names));
            }
            Err(e) => {
                self.say(&format!("WARN failed to recreate service(s) {:?}: {:#}", names, e));
                return;
            }
        }
        if self.prune {
            for (svc, old) in &built {
                let Some(old) = old else { continue };
                if self.c.image_id(&self.c.p.image(svc)).ok().flatten().as_deref() == Some(old.as_str()) {
                    continue;
                }
                // Only the image this rebuild replaced, and only while no
                // container uses it and no tag names it (not forced).
                if let Ok(v) = self.c.api.get(&format!("/images/{}/json", enc(old))) {
                    if v["RepoTags"].as_array().map(|t| t.is_empty()).unwrap_or(true) {
                        let _ = self.c.api.call("DELETE", &format!("/images/{}", enc(old)), None);
                    }
                }
            }
        }
    }
}

fn ops_wait(handle: &Container) -> Result<i64> {
    loop {
        match handle.current() {
            Ok(c) if c.running() || c.state.status == "restarting" => std::thread::sleep(Duration::from_millis(100)),
            Ok(c) => return Ok(c.state.exit_code as i64),
            Err(e) if e.downcast_ref::<crate::errdefs::ContainerLookupError>().is_some() => return Ok(0),
            Err(e) => return Err(e),
        }
    }
}

impl ComposeArgs {
    pub fn check_mode(&self) -> Result<()> {
        if self.dry_run {
            bail!("Compose dry run is unavailable. No command was run. Use 'fast-docker compose config' to review the configuration.");
        }
        if let ComposeCmd::Down { rmi: Some(mode), .. } = &self.cmd {
            if mode != "all" && mode != "local" {
                bail!("invalid value for --rmi: {}. Choose local or all.", mode);
            }
        }
        Ok(())
    }
}

pub fn main(a: ComposeArgs) -> i32 {
    match run(a) {
        Ok(code) => code,
        Err(e) => {
            if let Some(ExitCode(code, msg)) = e.downcast_ref::<ExitCode>() {
                eprintln!("{}", msg);
                return *code;
            }
            eprintln!("{:#}", e);
            1
        }
    }
}

fn run(a: ComposeArgs) -> Result<i32> {
    if let ComposeCmd::Version { short, format } = &a.cmd {
        if *short {
            println!("{}", COMPOSE_VERSION);
        } else if format.as_deref() == Some("json") {
            println!("{}", json!({"version": format!("v{}", COMPOSE_VERSION)}));
        } else {
            println!("Docker Compose version v{}", COMPOSE_VERSION);
        }
        return Ok(0);
    }
    if let ComposeCmd::Ls { all, quiet, format, filter } = &a.cmd {
        return cmd_ls(*all, *quiet, format.as_deref(), filter);
    }
    if let ComposeCmd::Up { watch: true, detach, wait, no_start, .. } = &a.cmd {
        if *detach || *wait || *no_start {
            bail!("--watch cannot be combined with {}", if *detach { "--detach" } else if *wait { "--wait" } else { "--no-start" });
        }
    }
    let p = Project::load(&a)?;
    let mut c = Compose { p, api: Api, out: Mutex::new(()), hook_prefix_width: AtomicUsize::new(0) };
    match a.cmd {
        ComposeCmd::Up { detach, build, no_build, force_recreate, no_recreate, no_deps, no_start, remove_orphans, scale, wait, wait_timeout, timeout, abort_on_container_exit, exit_code_from, pull, quiet_pull, no_log_prefix, no_color: _, always_recreate_deps: _, watch, services } => {
            let selected = c.p.select(&services, !no_deps)?;
            let scale = scale_map(&scale)?;
            // Watch rules are checked before anything is created, so a
            // misconfigured `develop` section fails without side effects.
            let triggers = if watch {
                Some(c.watch_triggers(&services)?)
            } else {
                None
            };
            let touched = c.converge(&selected, &scale, build, no_build, force_recreate, no_recreate, remove_orphans, pull.as_deref(), quiet_pull)?;
            if no_start {
                return Ok(0);
            }
            if let Some(triggers) = triggers {
                let attach: Vec<String> = if services.is_empty() { selected.clone() } else { services.clone() };
                c.announce_attach(&attach)?;
                for s in &selected {
                    c.start_service(s, Some(&touched), true)?;
                }
                return c.attach_and_watch(&attach, no_log_prefix, triggers, false, true);
            }
            if !detach && !wait {
                let attach: Vec<String> = if services.is_empty() { selected.clone() } else { services.clone() };
                c.announce_attach(&attach)?;
                for s in &selected {
                    c.start_service(s, Some(&touched), true)?;
                }
                let abort = abort_on_container_exit || exit_code_from.is_some();
                return c.attach_and_wait(&attach, no_log_prefix, abort, exit_code_from.as_deref(), timeout);
            }
            for s in &selected {
                c.start_service(s, Some(&touched), false)?;
            }
            if wait {
                let deadline = wait_timeout.map(|t| Instant::now() + Duration::from_secs(t));
                for s in &selected {
                    for ct in c.service_containers(s, true)? {
                        c.progress("Container", &ct.name, "Waiting");
                        loop {
                            let v = c.inspect(&ct.id)?;
                            let health = v["State"]["Health"]["Status"].as_str();
                            let running = v["State"]["Running"].as_bool().unwrap_or(false);
                            if !running && v["State"]["ExitCode"].as_i64() == Some(0) && c.p.services()[s]["restart"].is_null() {
                                c.progress("Container", &ct.name, "Exited");
                                break;
                            }
                            if running && health.map(|h| h == "healthy").unwrap_or(true) {
                                c.progress("Container", &ct.name, "Healthy");
                                break;
                            }
                            if health == Some("unhealthy") || (!running && v["State"]["ExitCode"].as_i64() != Some(0)) {
                                bail!("container {} {}", ct.name, if health == Some("unhealthy") { "is unhealthy" } else { "exited" });
                            }
                            if deadline.map(|d| Instant::now() > d).unwrap_or(false) {
                                bail!("timeout waiting for container {}", ct.name);
                            }
                            std::thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            }
            Ok(0)
        }
        ComposeCmd::Create { build, no_build, force_recreate, no_recreate, remove_orphans, scale, pull, services } => {
            let selected = c.p.select(&services, true)?;
            c.converge(&selected, &scale_map(&scale)?, build, no_build, force_recreate, no_recreate, remove_orphans, pull.as_deref(), false)?;
            Ok(0)
        }
        ComposeCmd::Start { services } => {
            let selected = c.p.select(&services, false)?;
            if c.selected_containers(&services, true)?.is_empty() {
                bail!("service {:?} has no container to start", selected.first().cloned().unwrap_or_default());
            }
            for s in &selected {
                c.start_service(s, None, false)?;
            }
            Ok(0)
        }
        ComposeCmd::Stop { timeout, services } => {
            let order = c.p.select(&services, false)?;
            for level in c.p.levels(&order).iter().rev() {
                let mut ctrs: Vec<Ctr> = Vec::new();
                for s in level {
                    ctrs.extend(c.service_containers(s, true)?.into_iter().filter(|x| c.needs_stop(x)));
                }
                c.for_each_parallel(ctrs, |c, ct| c.stop_container(ct, timeout))?;
            }
            Ok(0)
        }
        ComposeCmd::Restart { timeout, no_deps: _, services } => {
            let order = c.p.select(&services, false)?;
            for level in c.p.levels(&order) {
                let mut ctrs: Vec<Ctr> = Vec::new();
                for s in &level {
                    ctrs.extend(c.service_containers(s, true)?);
                }
                c.for_each_parallel(ctrs, |c, ct| {
                    c.progress("Container", &ct.name, "Restarting");
                    let t = timeout.map(|t| format!("?t={}", t)).unwrap_or_default();
                    c.api.post(&format!("/containers/{}/restart{}", ct.id, t), None)?;
                    c.progress("Container", &ct.name, "Started");
                    Ok(())
                })?;
            }
            Ok(0)
        }
        ComposeCmd::Down { volumes, rmi, remove_orphans, timeout, services } => cmd_down(&c, volumes, rmi.as_deref(), remove_orphans, timeout, &services),
        ComposeCmd::Rm { force, stop, volumes, services } => {
            let mut ctrs = c.selected_containers(&services, true)?;
            if stop {
                for ct in ctrs.iter().filter(|x| c.needs_stop(x)) {
                    c.stop_container(ct, None)?;
                }
                ctrs = c.selected_containers(&services, true)?;
            }
            let ctrs: Vec<Ctr> = ctrs.into_iter().filter(|x| !x.running()).collect();
            if ctrs.is_empty() {
                eprintln!("No stopped containers");
                return Ok(0);
            }
            let names = ctrs.iter().map(|x| x.name.clone()).collect::<Vec<_>>().join(", ");
            if force {
                println!("Going to remove {}", names);
            } else {
                eprint!("? Going to remove {} [y/N] ", names);
                let mut ans = String::new();
                std::io::stdin().read_line(&mut ans)?;
                if !ans.trim().eq_ignore_ascii_case("y") {
                    return Ok(0);
                }
            }
            c.for_each_parallel(ctrs, |c, ct| c.remove_container(ct, volumes, false))?;
            Ok(0)
        }
        ComposeCmd::Kill { signal, remove_orphans: _, services } => {
            let ctrs: Vec<Ctr> = c.selected_containers(&services, false)?;
            if ctrs.is_empty() {
                bail!("no containers to kill");
            }
            c.for_each_parallel(ctrs, |c, ct| {
                c.progress("Container", &ct.name, "Killing");
                c.api.post(&format!("/containers/{}/kill?signal={}", ct.id, enc(&signal)), None)?;
                c.progress("Container", &ct.name, "Killed");
                Ok(())
            })?;
            Ok(0)
        }
        ComposeCmd::Pause { services } => {
            let ctrs = c.selected_containers(&services, false)?;
            c.for_each_parallel(ctrs, |c, ct| {
                c.api.post(&format!("/containers/{}/pause", ct.id), None)?;
                c.progress("Container", &ct.name, "Paused");
                Ok(())
            })?;
            Ok(0)
        }
        ComposeCmd::Unpause { services } => {
            let ctrs = c.selected_containers(&services, false)?;
            c.for_each_parallel(ctrs, |c, ct| {
                c.api.post(&format!("/containers/{}/unpause", ct.id), None)?;
                c.progress("Container", &ct.name, "Unpaused");
                Ok(())
            })?;
            Ok(0)
        }
        ComposeCmd::Ps { all, quiet, list_services, format, status, filter, no_trunc, orphans: _, services } => cmd_ps(&c, all, quiet, list_services, format.as_deref(), &status, &filter, no_trunc, &services),
        ComposeCmd::Logs { follow, tail, timestamps, no_log_prefix, no_color: _, since, until, index, services } => {
            let mut ctrs = c.selected_containers(&services, true)?;
            if let Some(i) = index {
                ctrs.retain(|x| x.number == i);
            }
            let opts = logs_opts(follow, tail.as_deref(), timestamps, since.as_deref(), until.as_deref());
            let lock = Arc::new(Mutex::new(()));
            let project = c.p.name.clone();
            let width = ctrs.iter().map(|x| short_name(&project, &x.name).len()).max().unwrap_or(0) + 1;
            std::thread::scope(|sc| {
                for ct in &ctrs {
                    let lock = lock.clone();
                    let opts = &opts;
                    let prefix = if no_log_prefix { String::new() } else { format!("{:<w$} | ", short_name(&project, &ct.name), w = width) };
                    sc.spawn(move || {
                        if let Ok(container) = Container::load(&ct.id) {
                            let _ = stream_logs(&container, prefix, opts, lock);
                        }
                    });
                }
            });
            Ok(0)
        }
        ComposeCmd::Exec { detach, no_tty, user, workdir, env, privileged, index, service, command } => {
            c.p.service(&service)?;
            let ctrs = c.service_containers(&service, false)?;
            let ct = match index {
                Some(i) => ctrs.into_iter().find(|x| x.number == i),
                None => ctrs.into_iter().next(),
            }
            .ok_or_else(|| ExitCode(1, format!("service {:?} is not running", service)))?;
            let container = container::find(&ct.id)?;
            let env: Vec<String> = env.into_iter().map(|e| if e.contains('=') { e } else { match c.p.lookup_env(&e) { Some(v) => format!("{}={}", e, v), None => e } }).collect();
            let tty = !no_tty && tty::is_tty(0);
            let opts = exec::ExecOpts { cmd: command, tty, interactive: !detach, detach, env, user, workdir, privileged };
            exec::run_cli(&container, &opts)
        }
        ComposeCmd::Run { detach, rm, no_tty, interactive, env, entrypoint, name, user, workdir, volume, publish, label, service_ports, use_aliases, no_deps, build, pull, quiet_pull, remove_orphans, service, command: cmd } => {
            c.p.service(&service)?;
            let deps = if no_deps { Vec::new() } else { c.p.select(std::slice::from_ref(&service), true)?.into_iter().filter(|s| *s != service).collect() };
            if !deps.is_empty() {
                c.converge(&deps, &HashMap::new(), build, false, false, false, remove_orphans, pull.as_deref(), quiet_pull)?;
                for d in &deps {
                    c.start_service(d, None, false)?;
                }
            } else {
                c.ensure_networks(std::slice::from_ref(&service))?;
                c.ensure_volumes(std::slice::from_ref(&service))?;
            }
            let image_id = c.ensure_image(&service, build, false, pull.as_deref(), quiet_pull)?;
            let slug = util::random_id();
            let tty = !no_tty && tty::is_tty(0) && tty::is_tty(1);
            let o = Oneoff {
                cmd: if cmd.is_empty() { None } else { Some(cmd) },
                entrypoint: entrypoint.map(|e| shell_split(&e)).transpose()?,
                env,
                user,
                workdir,
                volumes: volume,
                publish,
                labels: label,
                service_ports,
                use_aliases,
                tty: tty || c.p.services()[&service]["tty"].as_bool().unwrap_or(false) && !no_tty,
                interactive: interactive && !detach,
                slug: slug.clone(),
            };
            let (mut body, _) = c.create_body(&service, 1, &image_id, Some(&o))?;
            let cname = name.unwrap_or_else(|| format!("{}-{}-run-{}", c.p.name, service, &slug[..12]));
            body["HostConfig"]["AutoRemove"] = json!(rm && detach);
            if let Some(ep) = body["NetworkingConfig"]["EndpointsConfig"].as_object_mut() {
                for v in ep.values_mut() {
                    if !use_aliases {
                        v["Aliases"] = json!([]);
                    }
                }
            }
            body["HostConfig"]["RestartPolicy"] = json!({"Name": "", "MaximumRetryCount": 0});
            let v = c.api.post(&format!("/containers/create?name={}", enc(&cname)), Some(&body))?;
            let id = scalar(&v["Id"]);
            c.connect_extra_networks(&id, &service, &cname)?;
            c.inject_secrets(&id, &service)?;
            if detach {
                c.api.post(&format!("/containers/{}/start", id), None)?;
                println!("{}", cname);
                return Ok(0);
            }
            let container = container::find(&id)?;
            let code = crate::cli::run_attached(&container, o.interactive, true)?;
            if rm {
                let _ = c.api.call("DELETE", &format!("/containers/{}?force=1", id), None);
            }
            Ok(code)
        }
        ComposeCmd::Config { services, volumes, networks, images, profiles, quiet, format, hash, output, no_interpolate: _, resolve_image_digests: _, services_filter } => cmd_config(&mut c, services, volumes, networks, images, profiles, quiet, format.as_deref(), hash.as_deref(), output.as_deref(), &services_filter),
        ComposeCmd::Top { services } => {
            let ctrs = c.selected_containers(&services, false)?;
            for ct in ctrs {
                let v = c.api.get(&format!("/containers/{}/top", ct.id))?;
                println!("{}", ct.name);
                let mut rows: Vec<Vec<String>> = vec![v["Titles"].as_array().into_iter().flatten().map(scalar).collect()];
                for r in v["Processes"].as_array().into_iter().flatten() {
                    rows.push(r.as_array().into_iter().flatten().map(scalar).collect());
                }
                let mut text = String::new();
                for r in &rows {
                    let widths: Vec<usize> = (0..r.len()).map(|i| rows.iter().map(|x| x.get(i).map(|c| c.chars().count()).unwrap_or(0)).max().unwrap_or(0)).collect();
                    for (i, cell) in r.iter().enumerate() {
                        text.push_str(cell);
                        text.push_str(&" ".repeat(widths[i] - cell.chars().count() + 3));
                    }
                    text.push('\n');
                }
                println!("{}", text);
            }
            Ok(0)
        }
        ComposeCmd::Port { protocol, index, service, private_port } => {
            c.p.service(&service)?;
            let ctrs = c.service_containers(&service, false)?;
            let ct = ctrs.into_iter().find(|x| x.number == index.unwrap_or(1)).ok_or_else(|| anyhow!("service {:?} is not running", service))?;
            let key = format!("{}/{}", private_port, protocol);
            let v = c.inspect(&ct.id)?;
            let b = v["NetworkSettings"]["Ports"][&key].as_array().and_then(|a| a.first()).ok_or_else(|| anyhow!("no port {} for container {}", key, ct.name))?;
            println!("{}:{}", b["HostIp"].as_str().unwrap_or(""), b["HostPort"].as_str().unwrap_or(""));
            Ok(0)
        }
        ComposeCmd::Images { quiet, format, services } => {
            let ctrs = c.selected_containers(&services, true)?;
            let mut rows: Vec<Value> = Vec::new();
            for ct in &ctrs {
                let img = c.api.get(&format!("/images/{}/json", enc(ct.summary["ImageID"].as_str().unwrap_or(""))))?;
                let tag = img["RepoTags"].as_array().and_then(|t| t.iter().filter_map(Value::as_str).find(|t| t.starts_with(ct.summary["Image"].as_str().unwrap_or("\u{0}")))).or_else(|| img["RepoTags"][0].as_str()).unwrap_or("<none>:<none>").to_string();
                let (repo, t) = tag.rsplit_once(':').unwrap_or((&tag, ""));
                rows.push(json!({"ID": scalar(&img["Id"]), "ContainerName": ct.name, "Repository": repo, "Tag": t, "Size": img["Size"].as_i64().unwrap_or(0), "Platform": format!("{}/{}", scalar(&img["Os"]), scalar(&img["Architecture"]))}));
            }
            if quiet {
                let ids: BTreeSet<String> = rows.iter().map(|r| scalar(&r["ID"])).collect();
                for i in ids {
                    println!("{}", i);
                }
            } else if format.as_deref() == Some("json") {
                println!("{}", serde_json::to_string(&rows)?);
            } else {
                let mut t = vec![vec!["CONTAINER".to_string(), "REPOSITORY".into(), "TAG".into(), "IMAGE ID".into(), "SIZE".into()]];
                for r in &rows {
                    let id = scalar(&r["ID"]);
                    t.push(vec![scalar(&r["ContainerName"]), scalar(&r["Repository"]), scalar(&r["Tag"]), id.trim_start_matches("sha256:")[..12].to_string(), util::human_size(r["Size"].as_u64().unwrap_or(0))]);
                }
                print!("{}", if format.is_none() { format::terminal_table(&t, "No images for these services. Try compose ps -a.", tab20) } else { tab20(&t) });
            }
            Ok(0)
        }
        ComposeCmd::Pull { quiet, ignore_pull_failures, include_deps, services } => {
            let selected = c.p.select(&services, include_deps)?;
            for s in selected {
                if c.p.services()[&s]["image"].is_null() {
                    continue;
                }
                if let Err(e) = c.pull(&s, &c.p.image(&s), quiet) {
                    if !ignore_pull_failures {
                        return Err(e);
                    }
                    eprintln!("WARNING: {}", e);
                }
            }
            Ok(0)
        }
        ComposeCmd::Build { no_cache, pull, quiet, build_arg, services } => {
            let selected = c.p.select(&services, false)?;
            for s in selected {
                if c.p.services()[&s]["build"].is_null() {
                    continue;
                }
                c.build(&s, no_cache, pull, quiet, &build_arg)?;
            }
            Ok(0)
        }
        ComposeCmd::Wait { down_project, services } => {
            let ctrs = c.selected_containers(&services, true)?;
            let mut code = 0;
            for ct in &ctrs {
                let v = c.api.post(&format!("/containers/{}/wait", ct.id), None)?;
                code = v["StatusCode"].as_i64().unwrap_or(0) as i32;
                println!("{}", code);
            }
            if down_project {
                cmd_down(&c, false, None, false, None, &[])?;
            }
            Ok(code)
        }
        ComposeCmd::Cp { all, archive: _, follow_link, index, source, destination } => cmd_cp(&c, all, follow_link, index, &source, &destination),
        ComposeCmd::Scale { no_deps, services } => {
            let scale = parse_scale_args(&services)?;
            let mut names: Vec<String> = scale.keys().cloned().collect();
            names.sort();
            let selected = c.p.select(&names, !no_deps)?;
            let touched = c.converge(&selected, &scale, false, false, false, false, false, None, false)?;
            for s in &selected {
                c.start_service(s, Some(&touched), false)?;
            }
            Ok(0)
        }
        ComposeCmd::Stats { all, format, no_stream, no_trunc, service } => {
            if let Some(s) = &service {
                c.p.service(s)?;
            }
            let pick = || -> Result<Vec<Container>> {
                let ctrs = c.containers(all, None)?;
                Ok(ctrs.iter().filter(|x| service.as_ref().is_none_or(|s| *s == x.service)).filter_map(|x| container::find(&x.id).ok()).filter(|x| all || x.running()).collect())
            };
            crate::cli::stats_loop(pick, no_stream, no_trunc, format)
        }
        ComposeCmd::Events { json, since, until, services } => cmd_events(&c, json, since.as_deref(), until.as_deref(), &services),
        ComposeCmd::Push { ignore_push_failures, include_deps, quiet, services } => {
            let selected = c.p.select(&services, include_deps)?;
            for s in selected {
                let svc = &c.p.services()[&s];
                // Like docker compose: only images this project builds are pushed.
                if svc["build"].is_null() || svc["image"].is_null() {
                    if !quiet {
                        c.progress("", &s, "Skipped");
                    }
                    continue;
                }
                let mut tags = vec![c.p.image(&s)];
                tags.extend(str_list(&svc["build"]["tags"]));
                for tag in tags {
                    if !quiet {
                        c.progress("", &tag, "Pushing");
                    }
                    match crate::transfer::push_to(&tag, true, &mut std::io::sink()) {
                        Ok(()) => {
                            if !quiet {
                                c.progress("", &tag, "Pushed");
                            }
                        }
                        Err(e) if ignore_push_failures => eprintln!("Pushing {}: {:#}", s, e),
                        Err(e) => return Err(e.context(format!("pushing {} for service {}", tag, s))),
                    }
                }
            }
            Ok(0)
        }
        ComposeCmd::Export { index, output, service } => {
            let ct = c.pick_container(&service, index, true)?;
            if output.is_some() {
                c.progress("", &ct.name, "Exporting");
            }
            crate::transfer::export(&ct.id, output.as_deref())?;
            Ok(0)
        }
        ComposeCmd::Watch { no_up, prune, quiet, services } => {
            let triggers = c.watch_triggers(&services)?;
            if !no_up {
                let selected = c.p.select(&services, true)?;
                let touched = c.converge(&selected, &HashMap::new(), false, false, false, false, false, None, quiet)?;
                for s in &selected {
                    c.start_service(s, Some(&touched), false)?;
                }
            }
            let session = WatchSession { c: &c, triggers, quiet, prune, out: Arc::new(Mutex::new(())), attach: None };
            session.run()?;
            Ok(0)
        }
        ComposeCmd::Attach { index, no_stdin, sig_proxy: _, detach_keys: _, service } => {
            let ct = c.pick_container(&service, index, false)?;
            crate::cli::cmd_attach(&ct.id, no_stdin)
        }
        ComposeCmd::Commit { author, change, index, message, pause, service, reference } => {
            let ct = c.pick_container(&service, index, false)?;
            let mut path = format!("/commit?container={}&pause={}", enc(&ct.id), pause);
            for (k, v) in [("repo", &reference), ("author", &author), ("comment", &message)] {
                if let Some(v) = v {
                    path.push_str(&format!("&{}={}", k, enc(v)));
                }
            }
            for ch in &change {
                path.push_str(&format!("&changes={}", enc(ch)));
            }
            c.progress("", &ct.name, "Committing");
            let v = c.api.post(&path, None)?;
            c.progress("", &ct.name, &format!("Committed as {}", scalar(&v["Id"])));
            Ok(0)
        }
        ComposeCmd::Volumes { format, quiet, services } => cmd_volumes(&c, quiet, &format, &services),
        ComposeCmd::Version { .. } | ComposeCmd::Ls { .. } => unreachable!(),
    }
}

/// `scale` arguments: `SERVICE=REPLICAS`, as docker compose words its errors.
fn parse_scale_args(args: &[String]) -> Result<HashMap<String, usize>> {
    args.iter()
        .map(|a| {
            let (k, n) = a.split_once('=').ok_or_else(|| anyhow!("invalid scale specifier: {}", a))?;
            let n: usize = n.parse().map_err(|_| anyhow!("invalid scale specifier: can't parse replica value as int: {}", a))?;
            Ok((k.to_string(), n))
        })
        .collect()
}

/// Splits a `compose cp` argument into service and path, as docker compose
/// does: absolute paths and paths starting with `.` are local.
fn split_cp_arg(arg: &str) -> (Option<&str>, &str) {
    if arg.starts_with('/') {
        return (None, arg);
    }
    match arg.split_once(':') {
        Some((svc, path)) if !svc.starts_with('.') => (Some(svc), path),
        _ => (None, arg),
    }
}

fn cmd_cp(c: &Compose, all: bool, follow: bool, index: Option<usize>, source: &str, destination: &str) -> Result<i32> {
    let (src_svc, src_path) = split_cp_arg(source);
    let (dst_svc, dst_path) = split_cp_arg(destination);
    let (service, from_service) = match (src_svc, dst_svc) {
        (Some(_), Some(_)) => bail!("copying between services is not supported"),
        (None, None) => bail!("unknown copy direction"),
        (Some(s), None) => (s, true),
        (None, Some(s)) => (s, false),
    };
    c.p.service(service)?;
    let targets: Vec<Ctr> = match index.filter(|i| *i > 0) {
        Some(_) => vec![c.pick_container(service, index, true)?],
        None => {
            let mut v: Vec<Ctr> = c.containers(true, if all { None } else { Some(false) })?.into_iter().filter(|x| x.service == service).collect();
            v.sort_by_key(|x| (x.oneoff, x.number));
            if v.is_empty() {
                bail!("no container found for service {:?}", service);
            }
            // Reading picks one container; writing reaches every replica.
            if from_service {
                v.truncate(1);
            }
            v
        }
    };
    // A tar stream on stdin can be read once: spool it so every replica
    // gets the whole archive.
    let spool = if !from_service && src_path == "-" && targets.len() > 1 {
        let tmp = crate::transfer::tempfile_path::TempPath::new()?;
        std::io::copy(&mut std::io::stdin().lock(), &mut std::fs::File::create(tmp.path())?).context("read archive from stdin")?;
        Some(tmp)
    } else {
        None
    };
    for ct in targets {
        let (src, dst) = if from_service { (format!("{}:{}", ct.name, src_path), dst_path.to_string()) } else { (src_path.to_string(), format!("{}:{}", ct.name, dst_path)) };
        let msg = format!("{} to {}", src, dst);
        if dst != "-" {
            c.progress("", &ct.name, &format!("Copying {}", msg));
        }
        crate::transfer::cp_with_input(&src, &dst, follow, spool.as_ref().map(|t| t.path())).with_context(|| format!("copy {}", msg))?;
        if dst != "-" {
            c.progress("", &ct.name, &format!("Copied {}", msg));
        }
    }
    Ok(0)
}

/// One `compose events` line: the container event without compose's own labels.
fn compose_event(ev: &Value, json_out: bool) -> String {
    let nanos = ev["timeNano"].as_i64().map(|n| n as i128).unwrap_or_else(|| ev["time"].as_i64().unwrap_or(0) as i128 * 1_000_000_000);
    let attrs: BTreeMap<String, String> = ev["Actor"]["Attributes"]
        .as_object()
        .map(|o| o.iter().filter(|(k, _)| !k.starts_with("com.docker.compose.")).map(|(k, v)| (k.clone(), scalar(v))).collect())
        .unwrap_or_default();
    let service = scalar(&ev["Actor"]["Attributes"][L_SERVICE]);
    let id = scalar(&ev["Actor"]["ID"]);
    let action = scalar(&ev["Action"]);
    if json_out {
        return json!({"time": util::rfc3339(nanos), "type": "container", "service": service, "id": id, "action": action, "attributes": attrs}).to_string();
    }
    let ts = util::rfc3339(nanos);
    let micros = ts.get(20..26).unwrap_or("000000");
    let mut line = format!("{} {}.{:0<6} container {} {}", &ts[..10], &ts[11..19], micros, action, id);
    if !attrs.is_empty() {
        line.push_str(&format!(" ({})", attrs.iter().map(|(k, v)| format!("{}={}", k, v)).collect::<Vec<_>>().join(", ")));
    }
    line
}

fn cmd_events(c: &Compose, json_out: bool, since: Option<&str>, until: Option<&str>, services: &[String]) -> Result<i32> {
    for s in services {
        c.p.service(s)?;
    }
    let parse = |v: Option<&str>| v.map(|t| crate::events::parse_time(t).ok_or_else(|| anyhow!("invalid timestamp {:?}", t))).transpose();
    let (since, until) = (parse(since)?, parse(until)?);
    let mut f = crate::filters::Filters::default();
    f.add("type", "container");
    f.add("label", &format!("{}={}", L_PROJECT, c.p.name));
    let filter = crate::events::Filter::new(f)?;
    let follow = until.is_none_or(|u| u > util::now_nanos());
    let mut out = std::io::stdout();
    crate::events::read(since, until, follow, &filter, |ev| {
        let attrs = &ev["Actor"]["Attributes"];
        if attrs[L_ONEOFF].as_str() == Some("True") || (!services.is_empty() && !services.iter().any(|s| attrs[L_SERVICE].as_str() == Some(s.as_str()))) {
            return true;
        }
        writeln!(out, "{}", compose_event(ev, json_out)).and_then(|_| out.flush()).is_ok()
    });
    Ok(0)
}

fn cmd_down(c: &Compose, volumes: bool, rmi: Option<&str>, remove_orphans: bool, timeout: Option<i64>, services: &[String]) -> Result<i32> {
    let all = c.containers(true, None)?;
    let known: BTreeSet<&String> = c.p.services().keys().collect();
    let targets: Vec<Ctr> = all.iter().filter(|x| (services.is_empty() || services.contains(&x.service)) && (known.contains(&x.service) || remove_orphans || x.oneoff)).cloned().collect();
    let orphans: Vec<&Ctr> = all.iter().filter(|x| !known.contains(&x.service) && !x.oneoff).collect();
    if !orphans.is_empty() && !remove_orphans {
        eprintln!("WARN[0000] Found orphan containers ([{}]) for this project. If you removed or renamed this service in your compose file, you can run this command with the --remove-orphans flag to clean it up. ", orphans.iter().map(|x| x.name.clone()).collect::<Vec<_>>().join(" "));
    }
    let order = c.p.order(&c.p.services().keys().cloned().collect())?;
    let mut groups: Vec<Vec<Ctr>> = c.p.levels(&order).iter().rev().map(|l| targets.iter().filter(|x| l.contains(&x.service)).cloned().collect()).collect();
    groups.push(targets.iter().filter(|x| !known.contains(&x.service)).cloned().collect());
    for g in groups {
        c.for_each_parallel(g, |c, ct| {
            if c.needs_stop(ct) {
                c.stop_container(ct, timeout)?;
            }
            c.remove_container(ct, false, false)
        })?;
    }
    if !services.is_empty() {
        return Ok(0);
    }
    let nets = c.api.get(&format!("/networks?filters={}", label_filter(&[format!("{}={}", L_PROJECT, c.p.name)])))?;
    let mut nets: Vec<Value> = nets.as_array().cloned().unwrap_or_default();
    nets.sort_by(|a, b| a["Name"].as_str().cmp(&b["Name"].as_str()));
    for n in nets {
        let name = scalar(&n["Name"]);
        c.progress("Network", &name, "Removing");
        match c.api.call("DELETE", &format!("/networks/{}", enc(&scalar(&n["Id"]))), None) {
            Ok(_) => c.progress("Network", &name, "Removed"),
            Err(e) => {
                c.progress("Network", &name, "Resource is still in use");
                let _ = e;
            }
        }
    }
    if volumes {
        let vols = c.api.get(&format!("/volumes?filters={}", label_filter(&[format!("{}={}", L_PROJECT, c.p.name)])))?;
        let mut vols: Vec<Value> = vols["Volumes"].as_array().cloned().unwrap_or_default();
        vols.sort_by(|a, b| a["Name"].as_str().cmp(&b["Name"].as_str()));
        for v in vols {
            let name = scalar(&v["Name"]);
            c.progress("Volume", &name, "Removing");
            c.api.call("DELETE", &format!("/volumes/{}", enc(&name)), None)?;
            c.progress("Volume", &name, "Removed");
        }
    }
    if let Some(mode) = rmi {
        let mut images: BTreeSet<String> = BTreeSet::new();
        for s in c.p.services().keys() {
            let svc = &c.p.services()[s];
            if mode == "all" || svc["image"].is_null() {
                images.insert(c.p.image(s));
            }
        }
        for img in images {
            if c.image_id(&img)?.is_none() {
                continue;
            }
            c.progress("Image", &img, "Removing");
            c.api.call("DELETE", &format!("/images/{}", enc(&img)), None)?;
            c.progress("Image", &img, "Removed");
        }
    }
    Ok(0)
}

/// `compose volumes`: the project's volumes (by project label). Naming
/// services narrows the list, as docker compose does, to the volumes their
/// running containers (one-off ones included) mount.
fn cmd_volumes(c: &Compose, quiet: bool, format: &str, services: &[String]) -> Result<i32> {
    for s in services {
        c.p.service(s)?;
    }
    let project = label_filter(&[format!("{}={}", L_PROJECT, c.p.name)]);
    let listed = c.api.get(&format!("/volumes?filters={}", project))?;
    let mut volumes: Vec<&Value> = listed["Volumes"].as_array().into_iter().flatten().collect();
    if !services.is_empty() {
        let used: HashSet<String> = c
            .containers(false, None)?
            .iter()
            .filter(|ct| services.contains(&ct.service))
            .flat_map(|ct| ct.summary["Mounts"].as_array().cloned().unwrap_or_default())
            .filter_map(|m| m["Name"].as_str().map(String::from))
            .collect();
        volumes.retain(|v| v["Name"].as_str().is_some_and(|n| used.contains(n)));
    }
    let rows: Vec<Value> = volumes
        .iter()
        .map(|v| {
            let labels = v["Labels"].as_object().into_iter().flatten().map(|(k, x)| (k.as_str(), x.as_str().unwrap_or("")));
            format::volume_row(v["Name"].as_str().unwrap_or(""), v["Driver"].as_str().unwrap_or(""), v["Mountpoint"].as_str().unwrap_or(""), v["Scope"].as_str().unwrap_or("local"), labels)
        })
        .collect();
    let template = if quiet {
        "{{.Name}}"
    } else if format.is_empty() || format == "table" {
        "table {{.Driver}}\t{{.Name}}"
    } else {
        format
    };
    print!("{}", format::render_list(template, &rows, &format::VOLUME_HEADERS)?);
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn cmd_ps(c: &Compose, all: bool, quiet: bool, list_services: bool, format: Option<&str>, status: &[String], filter: &[String], no_trunc: bool, services: &[String]) -> Result<i32> {
    let mut status: Vec<String> = status.to_vec();
    for f in filter {
        match f.split_once('=') {
            Some(("status", v)) => status.push(v.to_string()),
            _ => bail!("invalid filter {:?}", f),
        }
    }
    let ctrs: Vec<Ctr> = c.selected_containers(services, all || !status.is_empty())?.into_iter().filter(|x| status.is_empty() || status.contains(&x.state)).collect();
    if list_services {
        let svcs: BTreeSet<String> = ctrs.iter().map(|x| x.service.clone()).collect();
        for s in svcs {
            println!("{}", s);
        }
        return Ok(0);
    }
    if quiet {
        for x in &ctrs {
            println!("{}", x.id);
        }
        return Ok(0);
    }
    let rows: Vec<Value> = ctrs.iter().map(|x| ps_row(&c.p.name, x, no_trunc)).collect();
    match format.unwrap_or("table") {
        "json" => {
            for r in &rows {
                let pubs: Vec<String> = r["Publishers"].as_array().into_iter().flatten().map(|p| format!("{{\"URL\":{},\"TargetPort\":{},\"PublishedPort\":{},\"Protocol\":{}}}", p["URL"], p["TargetPort"], p["PublishedPort"], p["Protocol"])).collect();
                let mut r = r.clone();
                r["Publishers"] = json!("\u{0}pubs");
                println!("{}", go_json(&r)?.replace("\"\\u0000pubs\"", &format!("[{}]", pubs.join(","))));
            }
        }
        "table" => {
            let mut t = vec![vec!["NAME".to_string(), "IMAGE".into(), "COMMAND".into(), "SERVICE".into(), "CREATED".into(), "STATUS".into(), "PORTS".into()]];
            for r in &rows {
                t.push(vec![scalar(&r["Name"]), scalar(&r["Image"]), scalar(&r["Command"]), scalar(&r["Service"]), scalar(&r["RunningFor"]), scalar(&r["Status"]), scalar(&r["Ports"])]);
            }
            let empty = if !status.is_empty() || !services.is_empty() {
                "No matching containers. Try compose ps -a without filters."
            } else if all {
                "No project containers. See fast-docker compose up --help."
            } else {
                "No running services. Try fast-docker compose ps -a."
            };
            print!("{}", if format.is_none() { format::terminal_table(&t, empty, pad_table) } else { pad_table(&t) });
        }
        f => {
            let headers = [("ID", "ID"), ("Name", "NAME"), ("Names", "NAMES"), ("Image", "IMAGE"), ("Command", "COMMAND"), ("Service", "SERVICE"), ("CreatedAt", "CREATED AT"), ("RunningFor", "CREATED"), ("Status", "STATUS"), ("State", "STATE"), ("Ports", "PORTS"), ("Project", "PROJECT"), ("Health", "HEALTH"), ("ExitCode", "EXIT CODE"), ("Size", "SIZE"), ("Labels", "LABELS"), ("Mounts", "MOUNTS"), ("Networks", "NETWORKS"), ("LocalVolumes", "LOCAL VOLUMES")];
            print!("{}", format::render_list(f, &rows, &headers)?);
        }
    }
    Ok(0)
}

fn pad_table(rows: &[Vec<String>]) -> String {
    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let mut widths = vec![0usize; cols];
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(c.chars().count());
        }
    }
    let mut out = String::new();
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            out.push_str(c);
            if i + 1 < r.len() {
                out.push_str(&" ".repeat((widths[i] + 3).max(10) - c.chars().count()));
            }
        }
        out.push('\n');
    }
    out
}

fn go_json(v: &Value) -> Result<String> {
    Ok(serde_json::to_string(v)?.replace('<', "\\u003c").replace('>', "\\u003e").replace('&', "\\u0026"))
}

fn cmd_ls(all: bool, quiet: bool, format: Option<&str>, filter: &[String]) -> Result<i32> {
    let api = Api;
    let v = api.get(&format!("/containers/json?all=1&filters={}", label_filter(&[L_PROJECT.to_string()])))?;
    let mut projects: BTreeMap<String, (BTreeMap<String, usize>, BTreeSet<String>)> = BTreeMap::new();
    for ct in v.as_array().into_iter().flatten() {
        let l = &ct["Labels"];
        let entry = projects.entry(scalar(&l[L_PROJECT])).or_default();
        *entry.0.entry(scalar(&ct["State"])).or_default() += 1;
        for f in scalar(&l[L_FILES]).split(',').filter(|f| !f.is_empty()) {
            entry.1.insert(f.to_string());
        }
    }
    let mut rows: Vec<Value> = Vec::new();
    for (name, (states, files)) in projects {
        if !all && !states.contains_key("running") {
            continue;
        }
        let status = states.iter().map(|(s, n)| format!("{}({})", s, n)).collect::<Vec<_>>().join(", ");
        if filter.iter().any(|f| f.strip_prefix("name=").map(|n| !name.contains(n)).unwrap_or(false)) {
            continue;
        }
        rows.push(json!({"Name": name, "Status": status, "ConfigFiles": files.into_iter().collect::<Vec<_>>().join(",")}));
    }
    if quiet {
        for r in &rows {
            println!("{}", scalar(&r["Name"]));
        }
    } else if format == Some("json") {
        let items: Vec<String> = rows.iter().map(|r| format!("{{\"Name\":{},\"Status\":{},\"ConfigFiles\":{}}}", r["Name"], r["Status"], r["ConfigFiles"])).collect();
        println!("[{}]", items.join(","));
    } else {
        let mut t = vec![vec!["NAME".to_string(), "STATUS".into(), "CONFIG FILES".into()]];
        for r in &rows {
            t.push(vec![scalar(&r["Name"]), scalar(&r["Status"]), scalar(&r["ConfigFiles"])]);
        }
        let empty = if !filter.is_empty() || !all { "No matching projects. Try fast-docker compose ls -a." } else { "No projects. See fast-docker compose up --help." };
        print!("{}", if format.is_none() { format::terminal_table(&t, empty, tab20) } else { tab20(&t) });
    }
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn cmd_config(c: &mut Compose, services: bool, volumes: bool, networks: bool, images: bool, profiles: bool, quiet: bool, format: Option<&str>, hash: Option<&str>, output: Option<&str>, filter: &[String]) -> Result<i32> {
    let names: Vec<String> = c.p.select(filter, false)?;
    let mut sorted = names.clone();
    sorted.sort();
    if services {
        for s in &sorted {
            println!("{}", s);
        }
        return Ok(0);
    }
    if volumes {
        for k in c.p.doc["volumes"].as_object().into_iter().flatten().map(|(k, _)| k) {
            println!("{}", k);
        }
        return Ok(0);
    }
    if networks {
        for k in c.p.doc["networks"].as_object().into_iter().flatten().map(|(k, _)| k) {
            println!("{}", k);
        }
        return Ok(0);
    }
    if profiles {
        let mut all: BTreeSet<String> = BTreeSet::new();
        for s in c.p.services().values() {
            for p in str_list(&s["profiles"]) {
                all.insert(p);
            }
        }
        for p in all {
            println!("{}", p);
        }
        return Ok(0);
    }
    if images {
        for s in &sorted {
            println!("{}", c.p.image(s));
        }
        return Ok(0);
    }
    if let Some(h) = hash {
        let targets: Vec<String> = if h == "*" { sorted.clone() } else { h.split(',').map(String::from).collect() };
        for s in targets {
            println!("{} {}", s, config_hash(c.p.service(&s)?));
        }
        return Ok(0);
    }
    let fmt = match format.unwrap_or("yaml") {
        "json" => crate::compose_model::Fmt::Json,
        "yaml" => crate::compose_model::Fmt::Yaml,
        other => bail!("unsupported format {:?}", other),
    };
    let profiles = c.p.profiles.clone();
    let text = c.p.model.config(filter, &profiles, fmt)?;
    if quiet {
        return Ok(0);
    }
    match output {
        Some(path) if !text.is_empty() => std::fs::write(path, &text)?,
        _ => print!("{}", text),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(clap::Parser)]
    struct ComposeCli {
        #[command(flatten)]
        args: ComposeArgs,
    }

    fn parse(args: &[&str]) -> ComposeCmd {
        use clap::Parser;
        ComposeCli::try_parse_from(std::iter::once("compose").chain(args.iter().copied())).unwrap().args.cmd
    }

    #[test]
    fn dry_run_stops_before_project_actions() {
        use clap::Parser;
        let down = ComposeCli::try_parse_from(["compose", "down", "-v", "--rmi", "typo"]).unwrap();
        assert!(down.args.check_mode().is_err());
        for cmd in ["create", "down", "up"] {
            let args = ComposeCli::try_parse_from(["compose", "--dry-run", cmd]).unwrap().args;
            assert!(args.check_mode().is_err());
            assert!(ComposeCli::try_parse_from(["compose", cmd]).unwrap().args.check_mode().is_ok());
        }
    }

    #[test]
    fn commit_and_volumes_flags_parse_like_docker_compose() {
        match parse(&["commit", "web"]) {
            ComposeCmd::Commit { pause, reference, index, change, .. } => {
                assert!(pause, "pause defaults to true");
                assert_eq!((reference, index, change.len()), (None, None, 0));
            }
            _ => panic!("not commit"),
        }
        match parse(&["commit", "-p=false", "--index", "2", "-a", "me", "-m", "msg", "-c", "ENV A=1", "-c", "LABEL l=v", "web", "repo/x:1"]) {
            ComposeCmd::Commit { pause, reference, index, change, author, message, service } => {
                assert!(!pause);
                assert_eq!(service, "web");
                assert_eq!(reference.as_deref(), Some("repo/x:1"));
                assert_eq!(index, Some(2));
                assert_eq!(change, vec!["ENV A=1", "LABEL l=v"]);
                assert_eq!((author.as_deref(), message.as_deref()), (Some("me"), Some("msg")));
            }
            _ => panic!("not commit"),
        }
        match parse(&["volumes", "-q", "a", "b"]) {
            ComposeCmd::Volumes { quiet, format, services } => {
                assert!(quiet);
                assert_eq!(format, "table");
                assert_eq!(services, vec!["a", "b"]);
            }
            _ => panic!("not volumes"),
        }
    }

    fn project(yaml: &str, env: &str) -> Compose {
        use clap::Parser;
        let dir = std::env::temp_dir().join(format!("fast-docker-compose-{}", util::random_id()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("compose.yml");
        std::fs::write(&file, yaml).unwrap();
        std::fs::write(dir.join(".env"), env).unwrap();
        let args = ComposeCli::try_parse_from(["compose", "-p", "p", "-f", file.to_str().unwrap(), "config"]).unwrap().args;
        let p = Project::load(&args).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        Compose { p, api: Api, out: Mutex::new(()), hook_prefix_width: AtomicUsize::new(0) }
    }

    #[test]
    fn create_body_sends_device_requests_as_docker_compose_does() {
        let c = project(
            "services:
  none: {image: alpine}
  gpus:
    image: alpine
    gpus:
      - driver: nvidia
        count: 2
      - {}
      - device_ids: ['0', '1']
        capabilities: [compute, utility]
        options: {k: v, n: 1}
      - count: all
        options: ['a=b', c]
  both:
    image: alpine
    gpus: [{driver: cdi, device_ids: [v/c=1]}]
    deploy:
      resources:
        reservations:
          devices:
            - capabilities: [gpu]
            - {driver: nvidia, count: '3', capabilities: [tpu]}
",
            "",
        );
        let requests = |service: &str| c.create_body(service, 1, "sha256:x", None).unwrap().0["HostConfig"]["DeviceRequests"].clone();
        let request = |driver: &str, count: i64, ids: Value, capabilities: Value, options: Value| json!({"Driver": driver, "Count": count, "DeviceIDs": ids, "Capabilities": [capabilities], "Options": options});
        assert_eq!(requests("none"), Value::Null);
        assert_eq!(
            requests("gpus"),
            json!([
                request("nvidia", 2, Value::Null, json!(["gpu"]), Value::Null),
                request("", -1, Value::Null, json!(["gpu"]), Value::Null),
                request("", 0, json!(["0", "1"]), json!(["compute", "utility", "gpu"]), json!({"k": "v", "n": "1"})),
                request("", -1, Value::Null, json!(["gpu"]), json!({"a": "b", "c": ""})),
            ])
        );
        assert_eq!(
            requests("both"),
            json!([
                request("", -1, Value::Null, json!(["gpu"]), Value::Null),
                request("nvidia", 3, Value::Null, json!(["tpu"]), Value::Null),
                request("cdi", 0, json!(["v/c=1"]), json!(["gpu"]), Value::Null),
            ])
        );
    }

    #[test]
    fn device_requests_reject_what_docker_compose_rejects() {
        let error = |s: Value| device_requests("a", &s).unwrap_err().to_string();
        assert_eq!(error(json!({"gpus": "all"})), "services.a.gpus must be a list");
        assert_eq!(error(json!({"gpus": [{"count": 1, "device_ids": ["0"]}]})), "services.a.gpus.[]: \"count\" and \"device_ids\" attributes are exclusive");
        assert_eq!(error(json!({"gpus": [{"count": "x"}]})), "invalid value \"x\", the only value allowed is 'all' or a number");
    }

    #[test]
    fn environment_secrets_are_copied_into_the_container_not_mounted() {
        let c = project(
            "services:
  a:
    image: alpine
    secrets:
      - s
      - {source: s, target: rel, uid: '12', gid: '34', mode: 0440}
      - {source: s, target: /etc/abs}
secrets:
  s: {environment: SV}
",
            "SV=hello\n",
        );
        let body = c.create_body("a", 1, "sha256:x", None).unwrap().0;
        assert_eq!(body["HostConfig"]["Mounts"], json!([]));
        let files = environment_secrets(&c.p, &c.p.services()["a"]).unwrap();
        let entries: Vec<(String, u32, u64, u64, String)> = files
            .iter()
            .flat_map(|f| {
                let tar = f.archive().unwrap();
                tar::Archive::new(tar.as_slice())
                    .entries()
                    .unwrap()
                    .map(|e| {
                        let mut e = e.unwrap();
                        let mut content = String::new();
                        e.read_to_string(&mut content).unwrap();
                        let h = e.header();
                        (e.path().unwrap().display().to_string(), h.mode().unwrap(), h.uid().unwrap(), h.gid().unwrap(), content)
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        let entry = |path: &str, mode, uid, gid| (path.to_string(), mode, uid, gid, "hello".to_string());
        assert_eq!(entries, vec![entry("run/secrets/s", 0o444, 0, 0), entry("run/secrets/rel", 0o440, 12, 34), entry("etc/abs", 0o444, 0, 0)]);
    }

    #[test]
    fn an_environment_secret_needs_its_variable() {
        let c = project("services:\n  a: {image: alpine, secrets: [s]}\nsecrets:\n  s: {environment: FAST_DOCKER_TEST_UNSET}\n", "");
        let error = environment_secrets(&c.p, &c.p.services()["a"]).err().unwrap();
        assert_eq!(error.to_string(), "environment variable \"FAST_DOCKER_TEST_UNSET\" required by file \"p_s\" is not set");
    }

    #[test]
    fn hook_exec_bodies() {
        let hook = json!({"command": "sh -c 'echo a'", "user": "7", "privileged": true, "working_dir": "/etc", "environment": ["A=1", "B"]});
        assert_eq!(
            hook_exec(&hook, false).unwrap(),
            json!({"User": "7", "Privileged": true, "Env": ["A=1", "B"], "WorkingDir": "/etc", "Cmd": ["sh", "-c", "echo a"], "AttachStdout": false, "AttachStderr": false, "Detach": true})
        );
        assert_eq!(hook_exec(&json!({"command": ["true"]}), true).unwrap()["AttachStdout"], json!(true));
    }

    #[test]
    fn multiplexed_output_is_split_into_lines() {
        let frame = |stream: u8, text: &str| [&[stream, 0, 0, 0][..], &(text.len() as u32).to_be_bytes(), text.as_bytes()].concat();
        let data = [frame(1, "one\ntw"), frame(2, "o\n"), frame(1, "tail")].concat();
        let mut lines = Vec::new();
        demux_lines(data.as_slice(), |l| lines.push(l.to_string())).unwrap();
        assert_eq!(lines, ["one", "two", "tail"]);
    }

    #[test]
    fn interpolation_forms() {
        let env: HashMap<&str, &str> = HashMap::from([("A", "x"), ("E", "")]);
        let l = |n: &str| env.get(n).map(|v| v.to_string());
        assert_eq!(interpolate("$A ${A} $$A", &l).unwrap(), "x x $A");
        assert_eq!(interpolate("${E:-d} ${E-d} ${U-d} ${U:-${A}}", &l).unwrap(), "d  d x");
        assert_eq!(interpolate("${A:+set} ${E:+set} ${E+set}", &l).unwrap(), "set  set");
        assert_eq!(interpolate("${U:?need it}", &l).unwrap_err().to_string(), "required variable U is missing a value: need it");
    }

    #[test]
    fn dotenv_quotes_comments_and_refs() {
        let l = |_: &str| None;
        let v = parse_dotenv("# c\nA=1\nexport B=\"two $A\"\nC='lit $A'\nD=3 # trailing\n", &l).unwrap();
        assert_eq!(v, vec![("A".into(), "1".into()), ("B".into(), "two 1".into()), ("C".into(), "lit $A".into()), ("D".into(), "3".into())]);
    }

    #[test]
    fn port_syntaxes() {
        let p = parse_ports(&json!(["8080:80", "127.0.0.1:53:53/udp", "9000", "3000-3001:4000-4001", {"target": 443, "published": "8443", "host_ip": "0.0.0.0"}])).unwrap();
        assert_eq!(p[0], PortSpec { host_ip: "".into(), published: "8080".into(), target: 80, protocol: "tcp".into() });
        assert_eq!(p[1], PortSpec { host_ip: "127.0.0.1".into(), published: "53".into(), target: 53, protocol: "udp".into() });
        assert_eq!(p[2].published, "");
        assert_eq!((p[3].published.as_str(), p[3].target, p[4].published.as_str(), p[4].target), ("3000", 4000, "3001", 4001));
        assert_eq!(p[5].target, 443);
    }

    #[test]
    fn command_strings_split_like_a_shell() {
        assert_eq!(shell_split(r#"sh -c "echo hi; sleep 1" 'a b' c\ d"#).unwrap(), vec!["sh", "-c", "echo hi; sleep 1", "a b", "c d"]);
    }

    fn load_project(yaml: &str) -> Project {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("fast-docker-compose-load-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("compose.yaml");
        std::fs::write(&file, yaml).unwrap();
        Project::open(vec![file], dir, BTreeMap::new(), Some("p".into()), Vec::new()).unwrap()
    }

    #[test]
    fn levels_keep_dependencies_in_earlier_levels() {
        let yaml = "services:\n  db: {image: x}\n  cache: {image: x}\n  api: {image: x, depends_on: [db, cache]}\n  web: {image: x, depends_on: {api: {condition: service_healthy}}}\n  side: {image: x, network_mode: \"service:db\"}\n  lone: {image: x}\n";
        let p = load_project(yaml);
        let all: BTreeSet<String> = p.services().keys().cloned().collect();
        let order = p.order(&all).unwrap();
        let levels = p.levels(&order);
        assert_eq!(levels, vec![vec!["cache", "db", "lone"], vec!["api", "side"], vec!["web"]]);
        // Every dependency is in an earlier level; a subset ignores services outside it.
        let at = |s: &str| levels.iter().position(|l| l.iter().any(|x| x == s)).unwrap();
        for s in &order {
            for (d, ..) in p.deps(s) {
                assert!(at(&d) < at(s), "{} before {}", d, s);
            }
        }
        let sub: BTreeSet<String> = ["web".to_string(), "db".to_string()].into();
        assert_eq!(p.levels(&p.order(&sub).unwrap()), vec![vec!["db", "web"]]);
    }

    #[test]
    fn project_names_normalize() {
        assert_eq!(normalize_project_name("My.Proj_1"), "myproj_1");
        assert_eq!(normalize_project_name("-x"), "x");
    }

    #[test]
    fn cp_arguments_split_like_docker_compose() {
        assert_eq!(split_cp_arg("web:/etc/passwd"), (Some("web"), "/etc/passwd"));
        assert_eq!(split_cp_arg("/abs:path"), (None, "/abs:path"));
        assert_eq!(split_cp_arg("./rel:x"), (None, "./rel:x"));
        assert_eq!(split_cp_arg("file.txt"), (None, "file.txt"));
        assert_eq!(split_cp_arg("-"), (None, "-"));
        assert_eq!(split_cp_arg("web:"), (Some("web"), ""));
    }

    #[test]
    fn scale_arguments() {
        let m = parse_scale_args(&["web=3".into(), "db=0".into()]).unwrap();
        assert_eq!((m["web"], m["db"]), (3, 0));
        assert_eq!(parse_scale_args(&["web".into()]).unwrap_err().to_string(), "invalid scale specifier: web");
        assert_eq!(parse_scale_args(&["web=x".into()]).unwrap_err().to_string(), "invalid scale specifier: can't parse replica value as int: web=x");
        assert!(parse_scale_args(&["web=-1".into()]).is_err());
    }

    #[test]
    fn events_drop_compose_labels() {
        let ev = json!({
            "Type": "container", "Action": "start", "timeNano": 1_765_290_567_123_456_789i64,
            "Actor": {"ID": "abc", "Attributes": {"name": "p-web-1", "image": "img", L_SERVICE: "web", L_PROJECT: "p", "app": "x"}}
        });
        assert_eq!(compose_event(&ev, false), "2025-12-09 14:29:27.123456 container start abc (app=x, image=img, name=p-web-1)");
        let v: Value = serde_json::from_str(&compose_event(&ev, true)).unwrap();
        assert_eq!(v, json!({"time": "2025-12-09T14:29:27.123456789Z", "type": "container", "service": "web", "id": "abc", "action": "start", "attributes": {"app": "x", "image": "img", "name": "p-web-1"}}));
        let bare = json!({"Type": "container", "Action": "die", "time": 1_765_290_567i64, "Actor": {"ID": "abc", "Attributes": {}}});
        assert_eq!(compose_event(&bare, false), "2025-12-09 14:29:27.000000 container die abc");
    }
}

#[cfg(test)]
#[path = "bug_pbt/compose_g4b.rs"]
mod bug_pbt_g4b;
