mod remote;

use crate::container::{self, Container};
use crate::engine;
use crate::exec::{self, ExecOpts};
use crate::filters;
use crate::format;
use crate::image::{self, PullOutput};
use crate::inspect;
use crate::logs;
use crate::network;
use crate::ops::{self, CreateOpts};
use crate::runtime;
use crate::shim;
use crate::term;
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use clap::{ArgAction, Args, Parser, Subcommand};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::sync::atomic::{AtomicI32, Ordering};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const API_VERSION: &str = "1.57";

pub static EXPERIMENTAL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn experimental() -> bool {
    EXPERIMENTAL.load(std::sync::atomic::Ordering::Relaxed)
}

#[derive(Parser)]
#[command(name = "fast-docker", version = VERSION, about = "A fast, daemonless, Docker-compatible container engine", disable_help_subcommand = true,
    after_help = "Getting started:\n  fast-docker run --help\n  fast-docker ps -a\n  fast-docker logs --help")]
struct Cli {
    #[arg(long, global = true, hide = true)]
    debug: bool,
    #[arg(short = 'H', long, hide = true)]
    host: Option<String>,
    #[arg(skip)]
    misplaced_host: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args, Clone, Default)]
#[command(disable_help_flag = true)]
pub struct CreateArgs {
    #[arg(long, action = ArgAction::Help, help = "Print help")]
    pub help: Option<bool>,
    #[arg(short = 'd', long, help = "Start in background (run only)")]
    pub detach: bool,
    #[arg(short = 'i', long, help = "Keep standard input open")]
    pub interactive: bool,
    #[arg(short = 't', long, help = "Allocate a terminal")]
    pub tty: bool,
    #[arg(long, help = "Remove the container on exit")]
    pub rm: bool,
    #[arg(long, help = "Assign a container name")]
    pub name: Option<String>,
    #[arg(short = 'e', long = "env", help = "Set KEY=VALUE")]
    pub env: Vec<String>,
    #[arg(long = "env-file", help = "Read variables from a file")]
    pub env_file: Vec<String>,
    #[arg(short = 'v', long = "volume", help_heading = "Storage", help = "Mount SOURCE:PATH[:ro]")]
    pub volume: Vec<String>,
    #[arg(long, help_heading = "Storage", help = "Mount by type, source and target")]
    pub mount: Vec<String>,
    #[arg(long, help_heading = "Storage", help = "Mount a temporary filesystem")]
    pub tmpfs: Vec<String>,
    #[arg(short = 'p', long = "publish", help_heading = "Network", help = "Map HOST_PORT:CONTAINER_PORT")]
    pub publish: Vec<String>,
    #[arg(short = 'P', long = "publish-all", help_heading = "Network", help = "Publish all exposed ports")]
    pub publish_all: bool,
    #[arg(long, help_heading = "Network", help = "Declare a container port")]
    pub expose: Vec<String>,
    #[arg(short = 'w', long = "workdir", help = "Set the working directory")]
    pub workdir: Option<String>,
    #[arg(short = 'u', long, help = "Run as USER[:GROUP]")]
    pub user: Option<String>,
    #[arg(long, help = "Override the image entrypoint")]
    pub entrypoint: Option<String>,
    #[arg(short = 'h', long, help_heading = "Network", help = "Set the container hostname")]
    pub hostname: Option<String>,
    #[arg(long, help_heading = "Network", help = "Set the container domain name")]
    pub domainname: Option<String>,
    #[arg(long = "network", visible_alias = "net", help_heading = "Network", help = "Join a network")]
    pub network: Vec<String>,
    #[arg(long = "network-alias", visible_alias = "net-alias", help_heading = "Network", help = "Add a network alias")]
    pub network_alias: Vec<String>,
    #[arg(long, help_heading = "Network", help = "Set a DNS server")]
    pub dns: Vec<String>,
    #[arg(long = "dns-search", help_heading = "Network", help = "Add a DNS search domain")]
    pub dns_search: Vec<String>,
    #[arg(long = "dns-option", visible_alias = "dns-opt", help_heading = "Network", help = "Set a DNS option")]
    pub dns_option: Vec<String>,
    #[arg(long = "add-host", help_heading = "Network", help = "Add a HOST:IP mapping")]
    pub add_host: Vec<String>,
    #[arg(short = 'm', long, help_heading = "Resources", help = "Limit memory (e.g. 512m)")]
    pub memory: Option<String>,
    #[arg(long = "memory-swap", help_heading = "Resources", help = "Limit memory plus swap")]
    pub memory_swap: Option<String>,
    #[arg(long = "memory-reservation", help_heading = "Resources", help = "Set a soft memory limit")]
    pub memory_reservation: Option<String>,
    #[arg(long, help_heading = "Resources", help = "Limit CPU use (e.g. 1.5)")]
    pub cpus: Option<f64>,
    #[arg(short = 'c', long = "cpu-shares", help_heading = "Resources", help = "Set relative CPU weight")]
    pub cpu_shares: Option<i64>,
    #[arg(long = "cpu-quota", help_heading = "Resources", help = "Set CPU quota in microseconds")]
    pub cpu_quota: Option<i64>,
    #[arg(long = "cpu-period", help_heading = "Resources", help = "Set CPU period in microseconds")]
    pub cpu_period: Option<i64>,
    #[arg(long = "cpuset-cpus", help_heading = "Resources", help = "Select CPUs (e.g. 0-2,4)")]
    pub cpuset_cpus: Option<String>,
    #[arg(long = "cpuset-mems", help_heading = "Resources", help = "Select NUMA memory nodes")]
    pub cpuset_mems: Option<String>,
    #[arg(long = "blkio-weight", help_heading = "Resources", help = "Set block I/O weight")]
    pub blkio_weight: Option<u16>,
    #[arg(long = "blkio-weight-device", help_heading = "Resources", help = "Set DEVICE:WEIGHT")]
    pub blkio_weight_device: Vec<String>,
    #[arg(long = "device-read-bps", help_heading = "Resources", help = "Limit read bytes/s (DEVICE:RATE)")]
    pub device_read_bps: Vec<String>,
    #[arg(long = "device-write-bps", help_heading = "Resources", help = "Limit write bytes/s (DEVICE:RATE)")]
    pub device_write_bps: Vec<String>,
    #[arg(long = "device-read-iops", help_heading = "Resources", help = "Limit reads (DEVICE:IOPS)")]
    pub device_read_iops: Vec<String>,
    #[arg(long = "device-write-iops", help_heading = "Resources", help = "Limit writes (DEVICE:IOPS)")]
    pub device_write_iops: Vec<String>,
    #[arg(long = "device-cgroup-rule", help_heading = "Access and isolation", help = "Record a rule without enforcing it")]
    pub device_cgroup_rule: Vec<String>,
    #[arg(long = "memory-swappiness", help_heading = "Compatibility (ignored)", help = "Discarded with a warning")]
    pub memory_swappiness: Option<i64>,
    #[arg(long = "annotation", help = "Set an OCI annotation (KEY=VALUE)")]
    pub annotation: Vec<String>,
    #[arg(long = "link-local-ip", help_heading = "Network", help = "Set a link-local IP address")]
    pub link_local_ip: Vec<String>,
    #[arg(long = "pids-limit", help_heading = "Resources", help = "Limit process count")]
    pub pids_limit: Option<i64>,
    #[arg(long = "oom-score-adj", help_heading = "Resources", help = "Adjust the OOM score")]
    pub oom_score_adj: Option<i64>,
    #[arg(long, help_heading = "Access and isolation", help = "Grant extended host privileges")]
    pub privileged: bool,
    #[arg(long = "cap-add", help_heading = "Access and isolation", help = "Add a Linux capability")]
    pub cap_add: Vec<String>,
    #[arg(long = "cap-drop", help_heading = "Access and isolation", help = "Drop a Linux capability")]
    pub cap_drop: Vec<String>,
    #[arg(long = "security-opt", help_heading = "Access and isolation", help = "Set a security option")]
    pub security_opt: Vec<String>,
    #[arg(long = "read-only", help_heading = "Storage", help = "Make the root filesystem read-only")]
    pub read_only: bool,
    #[arg(long, help_heading = "Lifecycle and logs", help = "Set restart policy (omit with --rm)")]
    pub restart: Option<String>,
    #[arg(long = "shm-size", help_heading = "Storage", help = "Set shared memory size (e.g. 64m)")]
    pub shm_size: Option<String>,
    #[arg(long, help_heading = "Lifecycle and logs", help = "Run an init process as PID 1")]
    pub init: bool,
    #[arg(long, help_heading = "Resources", help = "Set NAME=SOFT[:HARD]")]
    pub ulimit: Vec<String>,
    #[arg(long, help_heading = "Access and isolation", help = "Set a kernel parameter (KEY=VALUE)")]
    pub sysctl: Vec<String>,
    #[arg(long, help_heading = "Access and isolation", help = "Expose a host device")]
    pub device: Vec<String>,
    #[arg(long = "group-add", help_heading = "Access and isolation", help = "Add a supplementary group")]
    pub group_add: Vec<String>,
    #[arg(long, help_heading = "Access and isolation", help = "Set IPC namespace mode")]
    pub ipc: Option<String>,
    #[arg(long, help_heading = "Access and isolation", help = "Set PID namespace mode")]
    pub pid: Option<String>,
    #[arg(long, help_heading = "Access and isolation", help = "Set UTS namespace mode")]
    pub uts: Option<String>,
    #[arg(long = "log-driver", help_heading = "Lifecycle and logs", help = "Select the logging driver")]
    pub log_driver: Option<String>,
    #[arg(long = "log-opt", help_heading = "Lifecycle and logs", help = "Set a logging option (KEY=VALUE)")]
    pub log_opt: Vec<String>,
    #[arg(long = "volumes-from", help_heading = "Storage", help = "Reuse another container's mounts")]
    pub volumes_from: Vec<String>,
    #[arg(long = "volume-driver", help_heading = "Storage", help = "Select the volume driver")]
    pub volume_driver: Option<String>,
    #[arg(long, help_heading = "Network", help = "Link to another container")]
    pub link: Vec<String>,
    #[arg(short = 'l', long, help = "Set KEY=VALUE")]
    pub label: Vec<String>,
    #[arg(long = "label-file", help = "Read labels from a file")]
    pub label_file: Vec<String>,
    #[arg(long, default_value = "missing", help = "Use missing, always or never")]
    pub pull: String,
    #[arg(long, help = "Select OS/ARCH")]
    pub platform: Option<String>,
    #[arg(long = "stop-signal", help_heading = "Lifecycle and logs", help = "Set the stop signal")]
    pub stop_signal: Option<String>,
    #[arg(long = "stop-timeout", help_heading = "Lifecycle and logs", help = "Set stop timeout in seconds")]
    pub stop_timeout: Option<i64>,
    #[arg(short = 'a', long, help_heading = "Compatibility (ignored)")]
    pub attach: Vec<String>,
    #[arg(long = "sig-proxy", default_value_t = true, action = ArgAction::Set, num_args = 0..=1, default_missing_value = "true", help_heading = "Lifecycle and logs", help = "Forward signals when attached")]
    pub sig_proxy: bool,
    #[arg(long = "detach-keys", help_heading = "Compatibility (ignored)")]
    pub detach_keys: Option<String>,
    #[arg(long, help = "Write the container ID to a file")]
    pub cidfile: Option<String>,
    #[arg(short = 'q', long, help_heading = "Compatibility (ignored)")]
    pub quiet: bool,
    #[arg(long = "health-cmd", help_heading = "Lifecycle and logs", help = "Set the health check command")]
    pub health_cmd: Option<String>,
    #[arg(long = "health-interval", help_heading = "Lifecycle and logs", help = "Set time between checks (e.g. 30s)")]
    pub health_interval: Option<String>,
    #[arg(long = "health-timeout", help_heading = "Lifecycle and logs", help = "Limit each check (e.g. 5s)")]
    pub health_timeout: Option<String>,
    #[arg(long = "health-retries", help_heading = "Lifecycle and logs", help = "Set the failure threshold")]
    pub health_retries: Option<i64>,
    #[arg(long = "health-start-period", help_heading = "Lifecycle and logs", help = "Allow startup time (e.g. 10s)")]
    pub health_start_period: Option<String>,
    #[arg(long = "no-healthcheck", help_heading = "Lifecycle and logs", help = "Disable the image health check")]
    pub no_healthcheck: bool,
    #[arg(long, help_heading = "Network", help = "Set the IPv4 address")]
    pub ip: Option<String>,
    #[arg(long, help_heading = "Network", help = "Set the IPv6 address")]
    pub ip6: Option<String>,
    #[arg(long = "mac-address", help_heading = "Network", help = "Set the MAC address")]
    pub mac_address: Option<String>,
    #[arg(long = "oom-kill-disable", help_heading = "Compatibility (ignored)", help = "Discarded with a warning")]
    pub oom_kill_disable: bool,
    #[arg(long, help_heading = "Access and isolation", help = "Set cgroup namespace mode")]
    pub cgroupns: Option<String>,
    #[arg(long = "cgroup-parent", help_heading = "Resources", help = "Select the parent cgroup")]
    pub cgroup_parent: Option<String>,
    #[arg(long, help_heading = "Access and isolation", help = "Select the runtime")]
    pub runtime: Option<String>,
    #[arg(long, help_heading = "Compatibility (ignored)")]
    pub userns: Option<String>,
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true, value_name = "IMAGE [COMMAND] [ARG...]")]
    pub args: Vec<String>,
}

#[derive(Subcommand)]
#[command(defer = true)]
enum NetworkCmd {
    #[command(about = "Create a network")]
    Create {
        #[arg(short = 'd', long, default_value = "bridge")]
        driver: String,
        #[arg(long)]
        subnet: Vec<String>,
        #[arg(long)]
        gateway: Vec<String>,
        #[arg(long)]
        internal: bool,
        #[arg(long)]
        ipv6: bool,
        #[arg(long = "ipam-driver")]
        ipam_driver: Option<String>,
        #[arg(long)]
        label: Vec<String>,
        #[arg(short = 'o', long = "opt")]
        opt: Vec<String>,
        #[arg(long)]
        attachable: bool,
        #[arg(long)]
        ingress: bool,
        name: String,
    },
    #[command(visible_alias = "list", about = "List networks")]
    Ls {
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(short = 'f', long)]
        filter: Vec<String>,
        #[arg(long = "no-trunc")]
        no_trunc: bool,
    },
    #[command(visible_alias = "remove", about = "Remove networks")]
    Rm {
        #[arg(short = 'f', long)]
        force: bool,
        #[arg(required = true)]
        names: Vec<String>,
    },
    #[command(about = "Show network details")]
    Inspect {
        #[arg(short = 'f', long)]
        format: Option<String>,
        #[arg(required = true)]
        names: Vec<String>,
    },
    #[command(about = "Remove unused networks")]
    Prune {
        #[arg(short = 'f', long)]
        force: bool,
        #[arg(long)]
        filter: Vec<String>,
    },
    #[command(about = "Connect a container to a network")]
    Connect {
        #[arg(long)]
        alias: Vec<String>,
        #[arg(long)]
        ip: Option<String>,
        #[arg(long)]
        ip6: Option<String>,
        network: String,
        container: String,
    },
    #[command(about = "Disconnect a container from a network")]
    Disconnect {
        #[arg(short = 'f', long)]
        force: bool,
        network: String,
        container: String,
    },
}

#[derive(Subcommand)]
#[command(defer = true)]
enum VolumeCmd {
    #[command(about = "Create a volume")]
    Create {
        #[arg(short = 'd', long, default_value = "local")]
        driver: String,
        #[arg(long)]
        label: Vec<String>,
        #[arg(short = 'o', long = "opt")]
        opt: Vec<String>,
        #[arg(long = "name")]
        name_flag: Option<String>,
        name: Option<String>,
    },
    #[command(visible_alias = "list", about = "List volumes")]
    Ls {
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(short = 'f', long)]
        filter: Vec<String>,
    },
    #[command(visible_alias = "remove", about = "Remove volumes")]
    Rm {
        #[arg(short = 'f', long)]
        force: bool,
        #[arg(required = true)]
        names: Vec<String>,
    },
    #[command(about = "Show volume details")]
    Inspect {
        #[arg(short = 'f', long)]
        format: Option<String>,
        #[arg(required = true)]
        names: Vec<String>,
    },
    #[command(about = "Remove unused volumes")]
    Prune {
        #[arg(short = 'f', long)]
        force: bool,
        #[arg(short = 'a', long)]
        all: bool,
        #[arg(long)]
        filter: Vec<String>,
    },
}

#[derive(Subcommand)]
#[command(defer = true)]
enum CheckpointCmd {
    #[command(about = "Save the state of a container")]
    Create {
        #[arg(long = "leave-running")]
        leave_running: bool,
        #[arg(long = "checkpoint-dir")]
        checkpoint_dir: Option<String>,
        container: String,
        checkpoint: String,
    },
    #[command(visible_alias = "list", about = "List saved checkpoints")]
    Ls {
        #[arg(long = "checkpoint-dir")]
        checkpoint_dir: Option<String>,
        container: String,
    },
    #[command(visible_alias = "remove", about = "Remove a saved checkpoint")]
    Rm {
        #[arg(long = "checkpoint-dir")]
        checkpoint_dir: Option<String>,
        container: String,
        checkpoint: String,
    },
}

#[derive(Subcommand)]
#[command(defer = true)]
enum PluginCmd {
    #[command(about = "Install a plugin")]
    Install {
        #[arg(long = "grant-all-permissions")]
        grant: bool,
        #[arg(long)]
        alias: Option<String>,
        #[arg(long)]
        disable: bool,
        remote: String,
        settings: Vec<String>,
    },
    #[command(about = "Create a plugin from a directory")]
    Create {
        name: String,
        context: String,
    },
    #[command(about = "Enable a plugin")]
    Enable {
        #[arg(long, default_value_t = 30)]
        timeout: u64,
        name: String,
    },
    #[command(about = "Disable a plugin")]
    Disable {
        #[arg(short = 'f', long)]
        force: bool,
        name: String,
    },
    #[command(visible_alias = "remove", about = "Remove plugins")]
    Rm {
        #[arg(short = 'f', long)]
        force: bool,
        #[arg(required = true)]
        names: Vec<String>,
    },
    #[command(visible_alias = "list", about = "List plugins")]
    Ls {
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(long = "no-trunc")]
        no_trunc: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(short = 'f', long)]
        filter: Vec<String>,
    },
    #[command(about = "Show plugin details")]
    Inspect {
        #[arg(short = 'f', long)]
        format: Option<String>,
        #[arg(required = true)]
        names: Vec<String>,
    },
    #[command(about = "Change plugin settings")]
    Set {
        name: String,
        #[arg(required = true)]
        settings: Vec<String>,
    },
    #[command(about = "Upload a plugin to a registry")]
    Push {
        name: String,
    },
}

#[derive(Subcommand)]
#[command(defer = true)]
enum BuilderCmd {
    /// Remove build cache
    Prune {
        #[arg(short = 'a', long)]
        all: bool,
        #[arg(short = 'f', long)]
        force: bool,
        #[arg(long)]
        filter: Vec<String>,
        #[arg(long = "keep-storage", visible_alias = "reserved-space")]
        keep_storage: Option<String>,
    },
    /// Show build cache disk usage
    Du {
        #[arg(long)]
        verbose: bool,
        #[arg(long)]
        filter: Vec<String>,
    },
}

#[derive(Subcommand)]
#[command(defer = true)]
enum SystemCmd {
    #[command(about = "Remove unused resources")]
    Prune {
        #[arg(short = 'a', long)]
        all: bool,
        #[arg(short = 'f', long)]
        force: bool,
        #[arg(long)]
        volumes: bool,
        #[arg(long)]
        filter: Vec<String>,
    },
    #[command(about = "Show disk usage by resource type")]
    Df {
        #[arg(short = 'v', long)]
        verbose: bool,
        #[arg(long)]
        format: Option<String>,
    },
    #[command(about = "Show system information")]
    Info {
        #[arg(short = 'f', long)]
        format: Option<String>,
    },
    #[command(about = "Serve the Docker Engine API on a Unix socket")]
    Service {
        #[arg(long, default_value = "/var/run/fast-docker.sock")]
        socket: String,
        #[arg(long = "authorization-plugin")]
        authorization_plugin: Vec<String>,
        #[arg(long)]
        experimental: bool,
    },
    #[command(about = "Stream engine events")]
    Events {
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        until: Option<String>,
        #[arg(short = 'f', long)]
        filter: Vec<String>,
        #[arg(long)]
        format: Option<String>,
    },
}

#[derive(Subcommand)]
#[command(defer = true)]
enum Cmd {
    #[command(about = "Create and start a container", after_help = "Examples:\n  fast-docker run --rm alpine echo hello\n  fast-docker run -d --name demo alpine sleep 300\n  fast-docker ps --filter name=demo")]
    Run(CreateArgs),
    #[command(about = "Create a container without starting it", after_help = "Example:\n  fast-docker create --name demo alpine echo hello\n  fast-docker start -a demo")]
    Create(CreateArgs),
    #[command(about = "Start stopped containers")]
    Start {
        #[arg(short = 'a', long, help = "Attach to output of the first container")]
        attach: bool,
        #[arg(short = 'i', long, help = "Attach input to the first container")]
        interactive: bool,
        #[arg(long, help = "Restore a named checkpoint")]
        checkpoint: Option<String>,
        #[arg(long = "checkpoint-dir", help = "Read checkpoints from this directory")]
        checkpoint_dir: Option<String>,
        #[arg(long = "detach-keys", help = "Ignored (compatibility only)")]
        detach_keys: Option<String>,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    #[command(about = "Stop running containers")]
    Stop {
        #[arg(short = 't', long = "time", visible_alias = "timeout", help = "Wait for shutdown in seconds")]
        time: Option<i64>,
        #[arg(short = 's', long, help = "Set the stop signal")]
        signal: Option<String>,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    #[command(about = "Restart containers")]
    Restart {
        #[arg(short = 't', long = "time", visible_alias = "timeout", help = "Wait for shutdown in seconds")]
        time: Option<i64>,
        #[arg(short = 's', long, help = "Set the stop signal")]
        signal: Option<String>,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    #[command(about = "Send a signal to running containers")]
    Kill {
        #[arg(short = 's', long, default_value = "KILL", help = "Select the signal to send")]
        signal: String,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    #[command(visible_alias = "remove", about = "Remove containers")]
    Rm {
        #[arg(short = 'f', long, help = "Kill running containers before removal")]
        force: bool,
        #[arg(short = 'v', long, help = "Remove anonymous volumes too")]
        volumes: bool,
        #[arg(short = 'l', long, help = "Ignored (compatibility only)")]
        link: bool,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    #[command(visible_alias = "ls", about = "List running containers", after_help = "Examples:\n  fast-docker ps -a --filter status=exited\n  fast-docker ps --format '{{.Names}}'")]
    Ps {
        #[arg(short = 'a', long, help = "Include stopped containers")]
        all: bool,
        #[arg(short = 'q', long, help = "Show only container IDs")]
        quiet: bool,
        #[arg(long = "no-trunc", help = "Show full IDs and commands")]
        no_trunc: bool,
        #[arg(short = 'l', long, help = "Show the newest container, even if stopped")]
        latest: bool,
        #[arg(short = 'n', long = "last", help = "Show the newest N, including stopped ones")]
        last: Option<usize>,
        #[arg(short = 's', long, help = "Include disk usage")]
        size: bool,
        #[arg(short = 'f', long, help = "Match KEY=VALUE, e.g. status=running")]
        filter: Vec<String>,
        #[arg(long, help = "Use json or a Go template")]
        format: Option<String>,
    },
    #[command(about = "Read container logs", after_help = "Example:\n  fast-docker logs --tail 50 --follow demo")]
    Logs {
        #[arg(short = 'f', long, help = "Stream new log entries")]
        follow: bool,
        #[arg(short = 'n', long, help = "Show the last N lines or all")]
        tail: Option<String>,
        #[arg(short = 't', long, help = "Show timestamps")]
        timestamps: bool,
        #[arg(long, help = "Start at RFC 3339 time or 10m ago")]
        since: Option<String>,
        #[arg(long, help = "End at RFC 3339 time or 5m ago")]
        until: Option<String>,
        #[arg(long, help = "Show extra log attributes")]
        details: bool,
        container: String,
    },
    #[command(about = "Run a command in a running container", after_help = "Example:\n  fast-docker exec -it demo sh")]
    Exec {
        #[arg(short = 'd', long, help = "Run in the background")]
        detach: bool,
        #[arg(short = 'i', long, help = "Keep standard input open")]
        interactive: bool,
        #[arg(short = 't', long, help = "Allocate a terminal")]
        tty: bool,
        #[arg(short = 'e', long = "env", help = "Set KEY=VALUE")]
        env: Vec<String>,
        #[arg(long = "env-file", help = "Read variables from a file")]
        env_file: Vec<String>,
        #[arg(short = 'u', long, help = "Run as USER[:GROUP]")]
        user: Option<String>,
        #[arg(short = 'w', long, help = "Set the working directory")]
        workdir: Option<String>,
        #[arg(long, help = "Grant extended host privileges")]
        privileged: bool,
        #[arg(long = "detach-keys", help = "Ignored (compatibility only)")]
        detach_keys: Option<String>,
        container: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        cmd: Vec<String>,
    },
    #[command(about = "Show object details as JSON")]
    Inspect {
        #[arg(short = 'f', long, help = "Format each result with a Go template")]
        format: Option<String>,
        #[arg(long = "type", help = "Limit lookup to one object type")]
        kind: Option<String>,
        #[arg(short = 's', long, help = "Include container disk usage")]
        size: bool,
        #[arg(required = true)]
        names: Vec<String>,
    },
    #[command(about = "Search a registry for images")]
    Search {
        #[arg(long, default_value_t = 25)]
        limit: usize,
        #[arg(short = 'f', long)]
        filter: Vec<String>,
        #[arg(long = "no-trunc")]
        no_trunc: bool,
        #[arg(long)]
        format: Option<String>,
        term: String,
    },
    #[command(about = "Download an image from a registry")]
    Pull {
        #[arg(short = 'q', long, help = "Hide progress")]
        quiet: bool,
        #[arg(long, help = "Select OS/ARCH")]
        platform: Option<String>,
        #[arg(short = 'a', long = "all-tags", help = "Ignored (compatibility only)")]
        all_tags: bool,
        image: String,
    },
    #[command(about = "Upload an image to a registry")]
    Push {
        #[arg(short = 'q', long)]
        quiet: bool,
        image: String,
    },
    #[command(about = "List local images", after_help = "Example:\n  fast-docker images --filter dangling=true")]
    Images {
        #[arg(short = 'a', long, help = "All local tags are shown by default")]
        all: bool,
        #[arg(short = 'q', long, help = "Show unique image IDs only")]
        quiet: bool,
        #[arg(long = "no-trunc", help = "Show full image IDs")]
        no_trunc: bool,
        #[arg(long, help = "Include repository digests")]
        digests: bool,
        #[arg(short = 'f', long, help = "Match KEY=VALUE, e.g. dangling=true")]
        filter: Vec<String>,
        #[arg(long, help = "Use json or a Go template")]
        format: Option<String>,
        repository: Option<String>,
    },
    #[command(about = "Remove local images or tags")]
    Rmi {
        #[arg(short = 'f', long)]
        force: bool,
        #[arg(long = "no-prune")]
        no_prune: bool,
        #[arg(required = true)]
        images: Vec<String>,
    },
    #[command(about = "Add a tag to a local image")]
    Tag {
        source: String,
        target: String,
    },
    #[command(about = "Show version information")]
    Version {
        #[arg(short = 'f', long)]
        format: Option<String>,
    },
    #[command(about = "Show system information")]
    Info {
        #[arg(short = 'f', long)]
        format: Option<String>,
    },
    #[command(about = "Wait for containers to stop and print exit codes")]
    Wait {
        #[arg(required = true)]
        containers: Vec<String>,
    },
    #[command(about = "Change resource limits or restart policies")]
    Update {
        #[arg(short = 'm', long)]
        memory: Option<String>,
        #[arg(long = "memory-swap")]
        memory_swap: Option<String>,
        #[arg(long = "memory-reservation")]
        memory_reservation: Option<String>,
        #[arg(long)]
        cpus: Option<f64>,
        #[arg(short = 'c', long = "cpu-shares")]
        cpu_shares: Option<i64>,
        #[arg(long = "cpu-quota")]
        cpu_quota: Option<i64>,
        #[arg(long = "cpu-period")]
        cpu_period: Option<i64>,
        #[arg(long = "cpuset-cpus")]
        cpuset_cpus: Option<String>,
        #[arg(long = "pids-limit")]
        pids_limit: Option<i64>,
        #[arg(long)]
        restart: Option<String>,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    #[command(about = "Suspend container processes")]
    Pause {
        #[arg(required = true)]
        containers: Vec<String>,
    },
    #[command(about = "Resume suspended container processes")]
    Unpause {
        #[arg(required = true)]
        containers: Vec<String>,
    },
    #[command(about = "Rename a container")]
    Rename {
        container: String,
        new_name: String,
    },
    #[command(about = "Show published container ports")]
    Port {
        container: String,
        port: Option<String>,
    },
    #[command(about = "List processes in a container")]
    Top {
        container: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        ps_args: Vec<String>,
    },
    #[command(about = "Monitor container resource usage")]
    Stats {
        #[arg(short = 'a', long, help = "Include stopped containers")]
        all: bool,
        #[arg(long = "no-stream", help = "Take one sample and exit")]
        no_stream: bool,
        #[arg(long = "no-trunc", help = "Show full container IDs")]
        no_trunc: bool,
        #[arg(long, help = "Use json or a Go template")]
        format: Option<String>,
        containers: Vec<String>,
    },
    #[command(about = "Connect to a running container's streams")]
    Attach {
        #[arg(long = "no-stdin")]
        no_stdin: bool,
        #[arg(long = "sig-proxy", default_value_t = true, action = ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
        sig_proxy: bool,
        #[arg(long = "detach-keys")]
        detach_keys: Option<String>,
        container: String,
    },
    #[command(about = "Copy files between the host and a container")]
    Cp {
        #[arg(short = 'a', long)]
        archive: bool,
        #[arg(short = 'L', long = "follow-link")]
        follow: bool,
        #[arg(short = 'q', long)]
        quiet: bool,
        src: String,
        dst: String,
    },
    #[command(about = "Show changes to a container's filesystem")]
    Diff {
        container: String,
    },
    #[command(about = "Create an image from a container")]
    Commit {
        #[arg(short = 'a', long)]
        author: Option<String>,
        #[arg(short = 'm', long)]
        message: Option<String>,
        #[arg(short = 'c', long)]
        change: Vec<String>,
        #[arg(short = 'p', long, default_value_t = true, action = ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
        pause: bool,
        container: String,
        repository: Option<String>,
    },
    #[command(about = "Save images to a tar archive")]
    Save {
        #[arg(short = 'o', long)]
        output: Option<String>,
        #[arg(required = true)]
        images: Vec<String>,
    },
    #[command(about = "Load images from a tar archive")]
    Load {
        #[arg(short = 'i', long)]
        input: Option<String>,
        #[arg(short = 'q', long)]
        quiet: bool,
    },
    #[command(about = "Export a container's filesystem as a tar archive")]
    Export {
        #[arg(short = 'o', long)]
        output: Option<String>,
        container: String,
    },
    #[command(about = "Create an image from a filesystem archive")]
    Import {
        #[arg(short = 'c', long)]
        change: Vec<String>,
        #[arg(short = 'm', long)]
        message: Option<String>,
        file: String,
        repository: Option<String>,
    },
    #[command(about = "Show an image's layer history")]
    History {
        #[arg(short = 'H', long, default_value_t = true, action = ArgAction::Set)]
        human: bool,
        #[arg(long = "no-trunc")]
        no_trunc: bool,
        #[arg(short = 'q', long)]
        quiet: bool,
        #[arg(long)]
        format: Option<String>,
        image: String,
    },
    #[command(about = "Build an image from a Dockerfile")]
    Build {
        #[arg(short = 't', long, help = "Tag the image as NAME[:TAG]")]
        tag: Vec<String>,
        #[arg(short = 'f', long, help = "Read this Dockerfile")]
        file: Option<String>,
        #[arg(long = "build-arg", help = "Set a build argument (KEY=VALUE)")]
        build_arg: Vec<String>,
        #[arg(long = "no-cache", help = "Build without using cached layers")]
        no_cache: bool,
        #[arg(short = 'q', long, help = "Print the resulting image ID only")]
        quiet: bool,
        #[arg(long, help = "Pull base images before building")]
        pull: bool,
        #[arg(long, help = "Build up to this stage")]
        target: Option<String>,
        #[arg(long, help = "Set KEY=VALUE")]
        label: Vec<String>,
        #[arg(long, help = "Select OS/ARCH")]
        platform: Option<String>,
        #[arg(long, help = "Ignored (compatibility only)")]
        network: Option<String>,
        #[arg(long, help = "Ignored (compatibility only)")]
        progress: Option<String>,
        #[arg(long, help = "Ignored (compatibility only)")]
        rm: Option<String>,
        #[arg(long, help = "Provide a build secret")]
        secret: Vec<String>,
        #[arg(long, help = "Provide an SSH agent")]
        ssh: Vec<String>,
        #[arg(long = "build-context", help = "Add a named context (NAME=SOURCE)")]
        build_context: Vec<String>,
        #[arg(long = "add-host", help = "Add a HOST:IP mapping")]
        add_host: Vec<String>,
        #[arg(long, help = "Select a frontend method")]
        call: Option<String>,
        #[arg(long, help = "Check the Dockerfile without building")]
        check: bool,
        context: String,
    },
    #[command(subcommand, about = "Manage container checkpoints")]
    Checkpoint(CheckpointCmd),
    #[command(subcommand, about = "Manage plugins")]
    Plugin(PluginCmd),
    #[command(about = "Stream engine events")]
    Events {
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        until: Option<String>,
        #[arg(short = 'f', long)]
        filter: Vec<String>,
        #[arg(long)]
        format: Option<String>,
    },
    #[command(about = "Sign in to a registry")]
    Login {
        #[arg(short = 'u', long, help = "Set the registry username")]
        username: Option<String>,
        #[arg(short = 'p', long, help = "Pass a password (prefer --password-stdin)")]
        password: Option<String>,
        #[arg(long = "password-stdin", help = "Read the password from standard input")]
        password_stdin: bool,
        server: Option<String>,
    },
    #[command(about = "Sign out of a registry")]
    Logout {
        server: Option<String>,
    },
    #[command(subcommand, about = "Manage the swarm")]
    Swarm(crate::swarm_cli::SwarmCmd),
    #[command(subcommand, about = "Manage swarm nodes")]
    Node(crate::swarm_cli::NodeCmd),
    #[command(subcommand, about = "Manage swarm services")]
    Service(crate::swarm_cli::ServiceCmd),
    #[command(subcommand, about = "Manage swarm secrets")]
    Secret(crate::swarm_cli::SecretCmd),
    #[command(subcommand, about = "Manage swarm configurations")]
    Config(crate::swarm_cli::SecretCmd),
    #[command(subcommand, about = "Manage stacks of swarm services")]
    Stack(crate::stack::StackCmd),
    // Subcommand arguments are built lazily (`defer`), so anything the
    // top-level help lists about a subcommand must be set on the variant.
    #[command(about = "Define and run multi-container applications with Docker")]
    Compose(crate::compose::ComposeArgs),
    #[command(subcommand, about = "Manage networks")]
    Network(NetworkCmd),
    #[command(subcommand, about = "Manage volumes")]
    Volume(VolumeCmd),
    #[command(subcommand, about = "Manage engine resources and the API service")]
    System(SystemCmd),
    #[command(subcommand, about = "Manage builds")]
    Builder(BuilderCmd),
    #[command(name = "container-prune", hide = true)]
    ContainerPrune {
        #[arg(short = 'f', long)]
        force: bool,
        #[arg(long)]
        filter: Vec<String>,
    },
    #[command(name = "image-prune", hide = true)]
    ImagePrune {
        #[arg(short = 'a', long)]
        all: bool,
        #[arg(short = 'f', long)]
        force: bool,
        #[arg(long)]
        filter: Vec<String>,
    },
}

fn rewrite_args(mut args: Vec<String>) -> Vec<String> {
    if args.len() < 3 {
        return args;
    }
    let group = args[1].clone();
    let sub = args[2].clone();
    let (group, sub) = (group.as_str(), sub.as_str());
    if group == "buildx" && matches!(sub, "prune" | "du") {
        args[1] = "builder".into();
        return args;
    }
    let mapped: Option<&str> = match (group, sub) {
        ("container", "ls" | "list" | "ps") => Some("ps"),
        ("container", "rm" | "remove") => Some("rm"),
        ("container", "prune") => Some("container-prune"),
        ("container", "inspect") => Some("inspect"),
        ("container", s) if [
            "run", "create", "start", "stop", "restart", "kill", "logs", "exec", "wait", "pause", "unpause", "rename",
            "port", "top", "stats", "attach", "cp", "diff", "commit", "export",
        ].contains(&s) => Some(s),
        ("image", "ls" | "list") => Some("images"),
        ("image", "rm" | "remove") => Some("rmi"),
        ("image", "prune") => Some("image-prune"),
        ("image", "inspect") => Some("inspect"),
        ("image", s) if ["pull", "push", "tag", "save", "load", "import", "history", "build"].contains(&s) => Some(s),
        ("builder", "build") | ("buildx", "build") => Some("build"),
        _ => None,
    };
    if let Some(m) = mapped {
        let is_inspect = m == "inspect";
        args.remove(1);
        args[1] = m.to_string();
        if is_inspect {
            args.insert(2, format!("--type={}", group));
        }
    }
    args
}

pub fn prog() -> String {
    std::env::args()
        .next()
        .and_then(|a| std::path::Path::new(&a).file_name().map(|f| f.to_string_lossy().to_string()))
        .unwrap_or_else(|| "fast-docker".into())
}

fn exit_on_closed_stdout() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info.payload().downcast_ref::<String>().map(String::as_str).or_else(|| info.payload().downcast_ref::<&str>().copied()).unwrap_or_default();
        if msg.starts_with("failed printing to std") && msg.contains("Broken pipe") {
            std::process::exit(128 + libc::SIGPIPE);
        }
        default(info);
    }));
}

fn parse_cli(args: &[String]) -> Result<Cli, clap::Error> {
    use clap::{CommandFactory, FromArgMatches};
    let command = Cli::command().mut_subcommands(|cmd| {
        let mut host = clap::Arg::new("engine_host").global(true).hide(true);
        if cmd.get_name() != "history" { host = host.short('H'); }
        if cmd.get_name() != "service" { host = host.long("host"); }
        cmd.arg(host)
    });
    let mut matches = command.try_get_matches_from(args)?;
    let misplaced_host = matches.subcommand().is_some_and(|(_, m)| m.contains_id("engine_host"));
    Ok(Cli { misplaced_host, ..Cli::from_arg_matches_mut(&mut matches)? })
}

pub fn main() -> i32 {
    exit_on_closed_stdout();
    let mut args: Vec<String> = std::env::args().collect();
    match engine::select(&args[1..]) {
        Ok(Ok(rest)) => {
            args.truncate(1);
            args.extend(rest);
        }
        Ok(Err(code)) => return code,
        Err(e) => {
            eprintln!("{e:#}");
            return crate::context::exit_code(&e);
        }
    }
    let args = rewrite_args(args);
    let cli = match parse_cli(&args) {
        Ok(c) => c,
        Err(e) => {
            let code = match e.kind() {
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => 0,
                _ => 125,
            };
            if e.kind() == clap::error::ErrorKind::DisplayHelp {
                if let Some(width) = format::terminal_width(1) {
                    let help = e.to_string();
                    if help.lines().any(|s| s.trim_end().len() > width) {
                        print!("{}", format::help_text(&help, width));
                        return code;
                    }
                }
            }
            let _ = e.print();
            return code;
        }
    };
    if cli.misplaced_host {
        eprintln!("-H/--host selects the engine and goes before the command: {} -H HOST COMMAND", prog());
        return 125;
    }
    // `run` and `create` frame errors like the docker CLI: flag errors found
    // before contacting the daemon get a usage hint and exit 125; daemon errors
    // do too for `run`, while `create` prints them plainly and exits 1.
    let subcmd = match cli.cmd {
        Cmd::Run(_) => Some("run"),
        Cmd::Create(_) => Some("create"),
        _ => None,
    };
    if let Cmd::Compose(a) = &cli.cmd {
        if let Err(e) = a.check_mode() {
            eprintln!("{e}");
            return 1;
        }
    }
    let run = if engine::remote().is_some() {
        remote::dispatch
    } else {
        ops::restore_after_boot();
        let _ = crate::swarm::ensure_daemon();
        dispatch
    };
    match run(cli.cmd) {
        Ok(code) => code,
        Err(e) if e.is::<engine::ConnectError>() => {
            eprintln!("{e}");
            1
        }
        Err(e) => {
            let msg = runtime::error_message(&e);
            let usage_hint = |sub: &str| eprintln!("\nRun '{} {} --help' for more information", prog(), sub);
            if e.downcast_ref::<Reported>().is_some() {
                if subcmd.is_some() { runtime::exit_code_of(&e) } else { 1 }
            } else if e.downcast_ref::<ClientError>().is_some() {
                match subcmd {
                    Some(sub) => {
                        eprintln!("{}: {}", prog(), msg);
                        usage_hint(sub);
                        125
                    }
                    None => {
                        eprintln!("{}", msg);
                        1
                    }
                }
            } else if subcmd == Some("run") {
                eprintln!("{}: Error response from daemon: {}", prog(), msg);
                usage_hint("run");
                runtime::exit_code_of(&e)
            } else {
                eprintln!("Error response from daemon: {}", msg);
                1
            }
        }
    }
}

#[derive(Debug)]
pub struct Reported;

impl std::fmt::Display for Reported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("error already reported")
    }
}

impl std::error::Error for Reported {}

#[derive(Debug)]
pub struct ClientError(pub String);

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ClientError {}

pub fn client_err(msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ClientError(msg.into()))
}

/// docker/cli pkg/kvfile: trailing whitespace belongs to the value, and a name
/// without a value is looked up or left out.
fn read_kv_file(path: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("open {}", path))?;
    let mut out = Vec::new();
    for line in text.strip_prefix('\u{feff}').unwrap_or(&text).lines().map(str::trim_start).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let (key, value) = line.split_once('=').map_or((line, None), |(k, v)| (k, Some(v)));
        if key.is_empty() {
            bail!("invalid env file ({}): no variable name on line '{}'", path, line);
        }
        if key.contains([' ', '\t']) {
            bail!("invalid env file ({}): variable '{}' contains whitespaces", path, key);
        }
        out.extend(value.map(String::from).or_else(|| lookup(key)).map(|v| format!("{}={}", key, v)));
    }
    Ok(out)
}

fn parse_labels(list: &[String]) -> BTreeMap<String, String> {
    list.iter()
        .map(|l| match l.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (l.clone(), String::new()),
        })
        .collect()
}

pub fn create_opts(a: &CreateArgs) -> Result<CreateOpts> {
    let mut o = CreateOpts::default();
    let image = a.args.first().ok_or_else(|| anyhow!("\"run\" requires at least 1 argument"))?.clone();
    let cmd: Vec<String> = a.args[1..].to_vec();
    o.spec.image = image;
    o.cmd = if cmd.is_empty() { None } else { Some(cmd) };
    o.entrypoint = a.entrypoint.as_ref().map(|e| if e.is_empty() { vec![] } else { vec![e.clone()] });
    let mut env = Vec::new();
    for f in &a.env_file {
        env.extend(read_kv_file(f, crate::vmguest::client_var)?);
    }
    env.extend(a.env.iter().cloned());
    o.env = env;
    o.volumes = a.volume.clone();
    o.mounts = a.mount.clone();
    o.tmpfs = a.tmpfs.clone();
    o.publish = a.publish.clone();
    o.expose = a.expose.clone();
    o.workdir = a.workdir.clone();
    o.user = a.user.clone();
    o.name = a.name.clone();
    o.pull = a.pull.clone();
    o.platform = a.platform.clone();
    o.runtime = a.runtime.clone().unwrap_or_default();
    // The docker CLI always sends OomKillDisable and sends MemorySwappiness
    // only when set (its -1 default means unset).
    o.oom_kill_disable = Some(a.oom_kill_disable);
    o.memory_swappiness = a.memory_swappiness.filter(|v| *v != -1);
    let s = &mut o.spec;
    s.tty = a.tty;
    s.open_stdin = a.interactive;
    s.stdin_once = a.interactive && !a.detach;
    s.auto_remove = a.rm;
    s.hostname = a.hostname.clone().unwrap_or_default();
    s.domainname = a.domainname.clone().unwrap_or_default();
    let nets: Vec<String> = a.network.iter().map(|n| if n == "default" { network::DEFAULT_NETWORK.to_string() } else { n.clone() }).collect();
    s.network = nets.first().cloned().unwrap_or_default();
    s.network_aliases = a.network_alias.clone();
    s.ip = a.ip.clone().unwrap_or_default();
    s.ip6 = a.ip6.clone().unwrap_or_default();
    s.mac_address = a.mac_address.clone().unwrap_or_default();
    s.extra_networks = nets.iter().skip(1).map(|n| container::NetAttach { name: n.clone(), ..Default::default() }).collect();
    s.dns = a.dns.clone();
    s.dns_search = a.dns_search.clone();
    s.dns_options = a.dns_option.clone();
    s.extra_hosts = a.add_host.iter().map(|h| h.replacen('=', ":", 1)).collect();
    s.memory = a.memory.as_deref().map(util::parse_bytes).transpose()?.unwrap_or(0);
    s.memory_swap = match a.memory_swap.as_deref() {
        Some("-1") => -1,
        Some(v) => util::parse_bytes(v)?,
        None => 0,
    };
    s.memory_reservation = a.memory_reservation.as_deref().map(util::parse_bytes).transpose()?.unwrap_or(0);
    s.nano_cpus = a.cpus.map(|c| (c * 1e9) as i64).unwrap_or(0);
    s.cpu_shares = a.cpu_shares.unwrap_or(0);
    s.cpu_quota = a.cpu_quota.unwrap_or(0);
    s.cpu_period = a.cpu_period.unwrap_or(0);
    s.cpuset_cpus = a.cpuset_cpus.clone().unwrap_or_default();
    s.cpuset_mems = a.cpuset_mems.clone().unwrap_or_default();
    s.blkio_weight = a.blkio_weight.unwrap_or(0);
    s.console_size = format::console_size();
    s.blkio_weight_device = a.blkio_weight_device.iter().map(|d| parse_weight_device(d)).collect::<Result<_>>()?;
    s.blkio_read_bps = a.device_read_bps.iter().map(|d| parse_throttle_device(d, true)).collect::<Result<_>>()?;
    s.blkio_write_bps = a.device_write_bps.iter().map(|d| parse_throttle_device(d, true)).collect::<Result<_>>()?;
    s.blkio_read_iops = a.device_read_iops.iter().map(|d| parse_throttle_device(d, false)).collect::<Result<_>>()?;
    s.blkio_write_iops = a.device_write_iops.iter().map(|d| parse_throttle_device(d, false)).collect::<Result<_>>()?;
    s.device_cgroup_rules = a.device_cgroup_rule.iter().map(|r| validate_device_cgroup_rule(r)).collect::<Result<_>>()?;
    s.annotations = parse_labels(&a.annotation);
    s.link_local_ips = a.link_local_ip.clone();
    s.cgroup_parent = a.cgroup_parent.clone().unwrap_or_default();
    s.cgroupns_mode = a.cgroupns.clone().unwrap_or_default();
    s.pids_limit = a.pids_limit.unwrap_or(0);
    s.oom_score_adj = a.oom_score_adj.unwrap_or(0);
    s.privileged = a.privileged;
    (s.cap_add, s.cap_drop) = effective_caps(&a.cap_add, &a.cap_drop);
    s.security_opt = a.security_opt.clone();
    s.read_only = a.read_only;
    if let Some(r) = &a.restart {
        let (name, max) = r.split_once(':').unwrap_or((r, "0"));
        // The docker CLI refuses this before asking the daemon; the daemon-side
        // checks (including the policy name) are in `ops::validate_create`.
        if a.rm && !matches!(name, "" | "no") {
            return Err(client_err("conflicting options: cannot specify both --restart and --rm"));
        }
        s.restart_policy = name.into();
        s.restart_max = max.parse().unwrap_or(0);
    }
    s.shm_size = a.shm_size.as_deref().map(util::parse_bytes).transpose()?.unwrap_or(0);
    s.init = a.init;
    s.ulimits = a.ulimit.clone();
    s.sysctls = parse_labels(&a.sysctl);
    s.devices = a.device.clone();
    s.group_add = a.group_add.clone();
    s.ipc_mode = a.ipc.clone().unwrap_or_default();
    s.pid_mode = a.pid.clone().unwrap_or_default();
    s.uts_mode = a.uts.clone().unwrap_or_default();
    s.log_driver = a.log_driver.clone().unwrap_or_default();
    s.log_opts = parse_labels(&a.log_opt);
    s.volumes_from = a.volumes_from.clone();
    s.volume_driver = a.volume_driver.clone().unwrap_or_default();
    s.links = a.link.clone();
    let mut labels = Vec::new();
    for f in &a.label_file {
        labels.extend(read_kv_file(f, |_| None)?);
    }
    labels.extend(a.label.iter().cloned());
    s.labels = parse_labels(&labels);
    if a.no_healthcheck {
        s.healthcheck = Some(crate::health::HealthConfig { test: vec!["NONE".into()], ..Default::default() });
    } else if a.health_cmd.is_some() || a.health_interval.is_some() || a.health_timeout.is_some() || a.health_retries.is_some() || a.health_start_period.is_some() {
        let d = |v: &Option<String>| -> Result<i64> { v.as_deref().map(crate::health::parse_duration).transpose().map(|x| x.unwrap_or(0)) };
        s.healthcheck = Some(crate::health::HealthConfig {
            test: a.health_cmd.as_ref().map(|c| vec!["CMD-SHELL".to_string(), c.clone()]).unwrap_or_default(),
            interval: d(&a.health_interval)?,
            timeout: d(&a.health_timeout)?,
            retries: a.health_retries.unwrap_or(0),
            start_period: d(&a.health_start_period)?,
            start_interval: 0,
        });
    }
    s.stop_signal = a.stop_signal.clone().unwrap_or_default();
    s.stop_timeout = a.stop_timeout;
    s.publish_all = a.publish_all;
    Ok(o)
}

/// Capability flags as the docker CLI (29) sends them: upper-cased, with a
/// `CAP_` prefix unless `ALL`, de-duplicated and sorted. It does not trim, let
/// `ALL` override the rest or cancel a capability both added and dropped.
fn effective_caps(add: &[String], drop: &[String]) -> (Vec<String>, Vec<String>) {
    let norm = |list: &[String]| -> Vec<String> {
        let set: std::collections::BTreeSet<String> = list
            .iter()
            .map(|c| c.to_uppercase())
            .map(|c| if c == "ALL" || c.starts_with("CAP_") { c } else { format!("CAP_{}", c) })
            .collect();
        set.into_iter().collect()
    };
    (norm(add), norm(drop))
}

fn split_device(spec: &str) -> Result<(&str, &str)> {
    let (path, val) = spec.split_once(':').ok_or_else(|| client_err(format!("bad format: {}", spec)))?;
    if !path.starts_with("/dev/") {
        return Err(client_err(format!("bad format for device path: {}", spec)));
    }
    Ok((path, val))
}

/// `--blkio-weight-device /dev/sda:200`
fn parse_weight_device(spec: &str) -> Result<Value> {
    let (path, w) = split_device(spec)?;
    match w.parse::<u16>() {
        Ok(w) if w == 0 || (10..=1000).contains(&w) => Ok(json!({"Path": path, "Weight": w})),
        _ => Err(client_err(format!("invalid weight for device: {}", spec))),
    }
}

/// `--device-read-bps /dev/sda:1mb` (`bytes`) or `--device-read-iops /dev/sda:1000`.
fn parse_throttle_device(spec: &str, bytes: bool) -> Result<Value> {
    let (path, rate) = split_device(spec)?;
    let parsed = if bytes { util::parse_bytes(rate).ok().and_then(|r| u64::try_from(r).ok()) } else { rate.parse::<u64>().ok() };
    match parsed {
        Some(r) => Ok(json!({"Path": path, "Rate": r})),
        None if bytes => Err(client_err(format!("invalid rate for device: {}. The correct format is <device-path>:<number>[<unit>]. Number must be a positive integer. Unit is optional and can be kb, mb, or gb", spec))),
        None => Err(client_err(format!("invalid rate for device: {}. The correct format is <device-path>:<number>. Number must be a positive integer", spec))),
    }
}

/// `--device-cgroup-rule 'c 1:3 rwm'`
fn validate_device_cgroup_rule(rule: &str) -> Result<String> {
    let ok = regex::Regex::new(r"^([acb]) ([0-9]+|\*):([0-9]+|\*) ([rwm]{1,3})$").map(|re| re.is_match(rule)).unwrap_or(false);
    if ok {
        Ok(rule.to_string())
    } else {
        Err(client_err(format!("invalid device cgroup format '{}'", rule)))
    }
}

static PROXY_PID: AtomicI32 = AtomicI32::new(0);

pub(crate) fn run_attached(c: &Container, stdin: bool, sig_proxy: bool) -> Result<i32> {
    let tty = c.spec.tty;
    let raw = if tty && stdin { crate::tty::RawMode::enable(0) } else { None };
    let mut h = shim::spawn(&c.id, Some(shim::AttachIo { stdin, tty }), 0, None)?;
    match h.wait_started() {
        shim::Started::Ok(pid) => {
            if tty {
                term::forward_winch(h.shim_pid);
            } else if sig_proxy {
                PROXY_PID.store(pid, Ordering::SeqCst);
                term::forward_signals(&PROXY_PID);
            }
        }
        shim::Started::Err(code, msg) => {
            drop(raw);
            if c.spec.auto_remove {
                let _ = ops::remove(c, true, true);
            }
            return Err(runtime::start_error(code, &msg));
        }
    }
    let code = h.wait_exit();
    drop(raw);
    unsafe {
        let mut st = 0;
        libc::waitpid(h.shim_pid, &mut st, libc::WNOHANG);
    }
    Ok(code.unwrap_or(125))
}

fn cmd_run(a: CreateArgs, start: bool) -> Result<i32> {
    let opts = create_opts(&a)?;
    let mut stderr = std::io::stderr();
    let warnings = ops::create_warnings(&opts);
    let c = ops::create(opts, &mut stderr)?;
    for w in warnings {
        eprintln!("WARNING: {}", w);
    }
    if let Some(f) = &a.cidfile {
        std::fs::write(f, &c.id)?;
    }
    if !start {
        println!("{}", c.id);
        return Ok(0);
    }
    if a.detach {
        ops::start_detached(&c)?;
        println!("{}", c.id);
        return Ok(0);
    }
    run_attached(&c, a.interactive, a.sig_proxy)
}

fn each<F: FnMut(&Container) -> Result<()>>(names: &[String], mut f: F) -> Result<i32> {
    let mut code = 0;
    for n in names {
        match container::find(n).and_then(|c| f(&c)) {
            Ok(()) => {}
            Err(e) => {
                eprintln!("Error response from daemon: {}", runtime::error_message(&e));
                code = 1;
            }
        }
    }
    Ok(code)
}

/// One `ps` row. `want`: the only fields the format reads (from
/// [`format::plain_fields`]); `None` builds every field. Fields not wanted
/// are left out, which also skips `Size` (a walk of the writable layer).
fn ps_row(c: &Container, no_trunc: bool, want: Option<&[String]>) -> Value {
    let field = |k: &str| want.is_none_or(|w| w.iter().any(|x| x == k));
    let mut m = serde_json::Map::new();
    let mut put = |k: &str, v: &dyn Fn() -> Value| {
        if field(k) {
            m.insert(k.to_string(), v());
        }
    };
    put("ID", &|| Value::from(if no_trunc { c.id.clone() } else { c.id[..12].to_string() }));
    put("Image", &|| Value::from(c.spec.image.clone()));
    put("Command", &|| {
        let cmd = c.command_line();
        let cmd = if !no_trunc && cmd.chars().count() > 20 { format!("{}…", cmd.chars().take(19).collect::<String>()) } else { cmd };
        Value::from(format!("\"{}\"", cmd))
    });
    put("CreatedAt", &|| {
        let created = util::rfc3339(c.created);
        Value::from(format!("{} {} +0000 UTC", &created[..10], &created[11..19]))
    });
    put("RunningFor", &|| Value::from(util::ago(c.created)));
    put("Ports", &|| Value::from(c.ports_string()));
    put("Status", &|| Value::from(c.status_string()));
    put("State", &|| Value::from(if c.running() && c.state.paused { "paused".to_string() } else { c.state.status.clone() }));
    put("Size", &|| Value::from(util::human_size(util::dir_size(&c.upper()))));
    put("Names", &|| Value::from(c.name.clone()));
    put("Labels", &|| Value::from(c.spec.labels.iter().map(|(k, v)| format!("{}={}", k, v)).collect::<Vec<_>>().join(",")));
    put("Mounts", &|| {
        Value::from(c.spec.mounts.iter().map(|m| if m.kind == "volume" { m.name[..m.name.len().min(15)].to_string() } else { m.source.clone() }).collect::<Vec<_>>().join(","))
    });
    put("Networks", &|| Value::from(c.network_names().join(",")));
    put("LocalVolumes", &|| Value::from(c.spec.mounts.iter().filter(|m| m.kind == "volume").count().to_string()));
    Value::Object(m)
}

const PS_HEADERS: [(&str, &str); 14] = [
    ("ID", "CONTAINER ID"),
    ("Image", "IMAGE"),
    ("Command", "COMMAND"),
    ("CreatedAt", "CREATED AT"),
    ("RunningFor", "CREATED"),
    ("Ports", "PORTS"),
    ("Status", "STATUS"),
    ("State", "STATE"),
    ("Size", "SIZE"),
    ("Names", "NAMES"),
    ("Labels", "LABELS"),
    ("Mounts", "MOUNTS"),
    ("Networks", "NETWORKS"),
    ("LocalVolumes", "LOCAL VOLUMES"),
];

#[allow(clippy::too_many_arguments)]
fn cmd_ps(all: bool, quiet: bool, no_trunc: bool, latest: bool, last: Option<usize>, size: bool, filter: Vec<String>, fmt: Option<String>) -> Result<i32> {
    let filtered = !filter.is_empty() || last == Some(0);
    let filter = filters::ContainerFilter::compile(filters::Filters::from_cli(&filter)?).map_err(|e| {
        if crate::tty::is_tty(2) && e.to_string().contains("invalid filter 'status=") {
            let width = format::terminal_width(2).unwrap_or(80);
            let values = format::wrap_words(&filters::CONTAINER_STATES.join(", "), width, "");
            anyhow!("{e}\nValid status values:\n{values}\nExample: fast-docker ps -a -f status=exited")
        } else {
            e
        }
    })?;
    let every = all || latest || last.is_some();
    let mut list: Vec<Container> = filter.candidates(every)?
        .into_iter()
        .filter(|c| !crate::managed::is_internal(c))
        .filter(|c| filter.matches(c))
        .collect();
    if latest {
        list.truncate(1);
    }
    if let Some(n) = last {
        list.truncate(n);
    }
    if quiet {
        let mut s = String::new();
        for c in &list {
            s.push_str(if no_trunc { &c.id[..] } else { c.short_id() });
            s.push('\n');
        }
        print!("{}", s);
        return Ok(0);
    }
    let want = format::plain_fields(ps_format(fmt.as_deref(), size));
    let rows: Vec<Value> = list.iter().map(|c| ps_row(c, no_trunc, want.as_deref())).collect();
    show_ps(&rows, size, filtered, every, fmt.as_deref())
}

fn ps_format(fmt: Option<&str>, size: bool) -> &str {
    let default = if size {
        "table {{.ID}}\t{{.Image}}\t{{.Command}}\t{{.RunningFor}}\t{{.Status}}\t{{.Ports}}\t{{.Names}}\t{{.Size}}"
    } else {
        "table {{.ID}}\t{{.Image}}\t{{.Command}}\t{{.RunningFor}}\t{{.Status}}\t{{.Ports}}\t{{.Names}}"
    };
    fmt.filter(|f| *f != "table").unwrap_or(default)
}

fn show_ps(rows: &[Value], size: bool, filtered: bool, every: bool, fmt: Option<&str>) -> Result<i32> {
    let empty = if filtered {
        "No matching containers. Try fast-docker ps -a without filters."
    } else if every {
        "No containers. See fast-docker run --help."
    } else {
        "No running containers. Try fast-docker ps -a."
    };
    print!("{}", format::list_output(ps_format(fmt, size), rows, &PS_HEADERS, fmt.is_none().then_some(empty))?);
    Ok(0)
}

fn image_rows(all_tags: bool, no_trunc: bool, digests: bool, repo: Option<&str>, filters: &[String]) -> Result<Vec<Value>> {
    let filter = filters::ImageFilter::compile(filters::Filters::from_cli(filters)?)?;
    let mut rows = Vec::new();
    for img in image::list()?.into_iter().filter(|i| i.listed() && filter.matches(i)) {
        let id = if no_trunc { img.display_id().to_string() } else { img.short_id().to_string() };
        let created = img.created_nanos();
        let size = util::human_size(img.meta.size);
        let mut entries: Vec<(String, String)> = img
            .tags
            .iter()
            .map(|t| {
                let (r, tag) = t.rsplit_once(':').unwrap_or((t, "<none>"));
                (r.to_string(), tag.to_string())
            })
            .collect();
        if entries.is_empty() {
            entries.push(("<none>".into(), "<none>".into()));
        }
        for (r, t) in entries {
            if filter.has_reference() && !filter.reference_match(&format!("{}:{}", r, t)) {
                continue;
            }
            if let Some(want) = repo {
                let (wr, wt) = want.rsplit_once(':').unwrap_or((want, ""));
                if r != wr || (!wt.is_empty() && t != wt) {
                    continue;
                }
            }
            let digest = img
                .meta
                .repo_digests
                .iter()
                .find(|d| d.starts_with(&format!("{}@", r)))
                .and_then(|d| d.split_once('@').map(|(_, x)| x.to_string()))
                .unwrap_or_else(|| "<none>".into());
            rows.push(json!({
                "Repository": r,
                "Tag": t,
                "ID": id,
                "Digest": digest,
                "CreatedSince": if created == 0 { "N/A".to_string() } else { util::ago(created) },
                "CreatedAt": util::rfc3339(created),
                "Size": size,
                "VirtualSize": size,
                "Containers": "N/A",
            }));
        }
        let _ = all_tags;
    }
    let _ = digests;
    Ok(rows)
}

const IMG_HEADERS: [(&str, &str); 8] = [
    ("Repository", "REPOSITORY"),
    ("Tag", "TAG"),
    ("ID", "IMAGE ID"),
    ("Digest", "DIGEST"),
    ("CreatedSince", "CREATED"),
    ("CreatedAt", "CREATED AT"),
    ("Size", "SIZE"),
    ("Containers", "CONTAINERS"),
];

pub fn json_pretty(v: &Value) -> String {
    let mut buf = Vec::new();
    let fmt = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, fmt);
    serde::Serialize::serialize(v, &mut ser).expect("serialize json");
    String::from_utf8(buf).expect("utf8 json")
}

fn cmd_inspect(names: Vec<String>, fmt: Option<String>, kind: Option<String>, size: bool) -> Result<i32> {
    let mut out = Vec::new();
    let mut code = 0;
    for n in &names {
        let k = kind.as_deref().unwrap_or("");
        let found: Result<Option<Value>> = (|| -> Result<Option<Value>> {
            if k.is_empty() || k == "container" {
                match container::find(n) {
                    Ok(c) => {
                        let mut v = inspect::container(&c);
                        if size {
                            inspect::add_size(&c, &mut v);
                        }
                        return Ok(Some(v));
                    }
                    Err(e) if e.downcast_ref::<crate::errdefs::ContainerLookupError>().is_some() => {}
                    Err(e) => return Err(e),
                }
            }
            if k.is_empty() || k == "image" {
                if let Ok(Some(id)) = image::resolve(n) {
                    if let Ok(img) = image::load(&id).map(|i| i.with_ref(n)) {
                        return Ok(Some(inspect::image(&img)));
                    }
                }
            }
            if k.is_empty() || k == "network" {
                if let Ok(nw) = network::find(n) {
                    return Ok(Some(inspect::network(&nw)?));
                }
            }
            if k.is_empty() || k == "volume" {
                if let Some(v) = ops::list_volumes().into_iter().find(|v| &v.name == n) {
                    return Ok(Some(inspect::volume(&v)));
                }
            }
            Ok(None)
        })();
        match found {
            Ok(Some(v)) => out.push(v),
            Ok(None) => {
                eprintln!("Error: No such object: {}", n);
                code = 1;
            }
            Err(e) => {
                eprintln!("Error: {:#}", e);
                code = 1;
            }
        }
    }
    print_inspect(&out, fmt.as_deref())?;
    Ok(code)
}

pub fn print_inspect(items: &[Value], fmt: Option<&str>) -> Result<()> {
    match fmt {
        Some(f) => {
            let tpl = format::Template::new(f).map_err(|e| client_err(format!("template parsing error: {}", e)))?.missing_key_error();
            let mut failed = false;
            for v in items {
                match tpl.render(&crate::inspect::typed_view(v)) {
                    Ok(line) => println!("{}", line),
                    Err(e) => {
                        eprintln!("template parsing error: {}", e);
                        failed = true;
                    }
                }
            }
            if failed {
                return Err(anyhow::Error::new(Reported));
            }
        }
        None => println!("{}", json_pretty(&Value::Array(items.to_vec()))),
    }
    Ok(())
}

fn log_time(s: &str) -> Option<i128> {
    if let Some(t) = util::parse_rfc3339(s) {
        return Some(t);
    }
    let (num, unit) = s.split_at(s.find(|ch: char| !ch.is_ascii_digit()).unwrap_or(s.len()));
    let n: i128 = num.parse().ok()?;
    let mult: i128 = match unit {
        "s" | "" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return None,
    };
    if unit.is_empty() {
        return Some(n * 1_000_000_000);
    }
    Some(util::now_nanos() - n * mult * 1_000_000_000)
}

fn cmd_logs(name: &str, follow: bool, tail: Option<String>, timestamps: bool, details: bool, since: Option<String>, until: Option<String>) -> Result<i32> {
    let c = container::find(name)?;
    if c.spec.log_driver == "none" {
        bail!("configured logging driver does not support reading");
    }
    let opts = logs::ReadOpts {
        follow,
        tail: tail.filter(|t| t != "all").and_then(|t| t.parse().ok()),
        since: since.as_deref().and_then(log_time),
        until: until.as_deref().and_then(log_time),
        timestamps,
        details,
    };
    let id = c.id.clone();
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    logs::read(
        &c.log_path(),
        &opts,
        || Container::load(&id).map(|c| c.running() || c.state.status == "restarting").unwrap_or(false),
        |e, data| {
            let r = if e.stream == "stderr" {
                stderr.lock().write_all(data)
            } else {
                let mut l = stdout.lock();
                l.write_all(data).and_then(|_| l.flush())
            };
            r.is_ok()
        },
    )?;
    Ok(0)
}

pub fn cmd_attach(name: &str, no_stdin: bool) -> Result<i32> {
    let c = container::find(name)?;
    if !c.running() {
        bail!("You cannot attach to a stopped container, start it first");
    }
    let code = attach_socket(&c, !no_stdin && c.spec.open_stdin)?;
    Ok(code)
}

fn attach_socket(c: &Container, stdin: bool) -> Result<i32> {
    use std::io::Read;
    let mut s = shim::connect_client(&c.dir()).context("attach to container monitor")?;
    s.write_all(format!("{}\n", json!({"stdin": stdin, "stdout": true, "stderr": true})).as_bytes())?;
    let tty = c.spec.tty;
    let raw = if tty && stdin { crate::tty::RawMode::enable(0) } else { None };
    let mut reader = s.try_clone()?;
    if stdin {
        let mut w = s.try_clone()?;
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut prev_ctrl_p = false;
            loop {
                let n = match std::io::stdin().read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                for &b in &buf[..n] {
                    if prev_ctrl_p && b == 0x11 {
                        let _ = w.shutdown(std::net::Shutdown::Both);
                        return;
                    }
                    prev_ctrl_p = b == 0x10;
                }
                if w.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            let _ = w.shutdown(std::net::Shutdown::Write);
        });
    }
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    if tty {
        let _ = std::io::copy(&mut reader, &mut out);
    } else {
        let mut hdr = [0u8; 8];
        while reader.read_exact(&mut hdr).is_ok() {
            let len = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
            let mut data = vec![0u8; len];
            if reader.read_exact(&mut data).is_err() {
                break;
            }
            if hdr[0] == 2 {
                let _ = err.write_all(&data);
            } else {
                let _ = out.write_all(&data);
                let _ = out.flush();
            }
        }
    }
    drop(raw);
    let code = ops::wait_stopped(&c.id, std::time::Duration::from_millis(500))?.map(|c| c.state.exit_code).unwrap_or(0);
    Ok(code)
}

fn cmd_start(names: Vec<String>, attach: bool, interactive: bool) -> Result<i32> {
    if attach || interactive {
        let c = container::find(&names[0])?;
        if c.running() {
            return attach_socket(&c, interactive);
        }
        return run_attached(&c, interactive && c.spec.open_stdin, true);
    }
    each(&names, |c| {
        ops::start_detached(c)?;
        println!("{}", names.iter().find(|n| c.id.starts_with(n.as_str()) || &c.name == *n).cloned().unwrap_or_else(|| c.name.clone()));
        Ok(())
    })
}

fn cmd_images(quiet: bool, no_trunc: bool, digests: bool, filter: Vec<String>, fmt: Option<String>, repo: Option<String>, all: bool) -> Result<i32> {
    let rows = image_rows(all, no_trunc, digests, repo.as_deref(), &filter)?;
    show_images(rows, quiet, digests, repo.is_some() || !filter.is_empty(), fmt)
}

fn show_images(rows: Vec<Value>, quiet: bool, digests: bool, narrowed: bool, fmt: Option<String>) -> Result<i32> {
    if quiet {
        let mut seen = Vec::new();
        for r in rows {
            let id = r["ID"].as_str().unwrap_or_default().to_string();
            if !seen.contains(&id) {
                println!("{}", id);
                seen.push(id);
            }
        }
        return Ok(0);
    }
    let default = if digests {
        "table {{.Repository}}\t{{.Tag}}\t{{.Digest}}\t{{.ID}}\t{{.CreatedSince}}\t{{.Size}}"
    } else {
        "table {{.Repository}}\t{{.Tag}}\t{{.ID}}\t{{.CreatedSince}}\t{{.Size}}"
    };
    let empty = if narrowed {
        "No matching images. Try fast-docker images -a."
    } else {
        "No images listed. See fast-docker pull --help."
    };
    print!("{}", format::list_output(fmt.as_deref().unwrap_or(default), &rows, &IMG_HEADERS, fmt.is_none().then_some(empty))?);
    Ok(0)
}

fn containers_using(image_id: &str) -> Result<Vec<Container>> {
    Ok(container::list_all()?.into_iter().filter(|c| c.spec.image_id == image_id).collect())
}

fn cmd_rmi(names: Vec<String>, force: bool) -> Result<i32> {
    let mut code = 0;
    for n in names {
        let res = (|| -> Result<()> {
            let id = image::resolve(&n)?.ok_or_else(|| anyhow!("No such image: {}", n))?;
            let img = image::load(&id)?;
            let by_tag = crate::reference::Reference::parse(&n).ok().and_then(|r| r.tagged_key()).filter(|k| img.tags.contains(k));
            if let Some(tag) = &by_tag {
                if img.tags.len() > 1 {
                    image::untag(tag)?;
                    println!("Untagged: {}", tag);
                    return Ok(());
                }
            } else if img.tags.len() > 1 && !force {
                bail!("conflict: unable to delete {} (must be forced) - image is referenced in multiple repositories", img.short_id());
            }
            let users = containers_using(&id)?;
            if !users.is_empty() && !force {
                let c = &users[0];
                bail!(
                    "conflict: unable to remove repository reference \"{}\" (must force) - container {} is using its referenced image {}",
                    n,
                    c.short_id(),
                    img.short_id()
                );
            }
            for t in &img.tags {
                println!("Untagged: {}", t);
            }
            for d in &img.meta.repo_digests {
                println!("Untagged: {}", d);
            }
            if users.is_empty() {
                image::delete(&id)?;
                println!("Deleted: {}", img.display_id());
                image::gc_layers()?;
            } else {
                for t in &img.tags {
                    image::untag(t)?;
                }
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("Error response from daemon: {}", runtime::error_message(&e));
            code = 1;
        }
    }
    Ok(code)
}

pub fn version_json() -> Value {
    let (arch, _) = image::host_platform();
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default().trim().to_string();
    let mut v = json!({
        "Platform": {"Name": "fast-docker Engine"},
        "Components": [{"Name": "Engine", "Version": VERSION, "Details": {"ApiVersion": API_VERSION, "Arch": arch, "Os": "linux", "KernelVersion": kernel, "MinAPIVersion": "1.40", "Experimental": experimental().to_string()}}],
        "Version": VERSION,
        "ApiVersion": API_VERSION,
        "MinAPIVersion": "1.40",
        "GitCommit": "fast-docker",
        "GoVersion": "rust",
        "Os": "linux",
        "Arch": arch,
        "KernelVersion": kernel,
        "BuildTime": "",
    });
    if experimental() {
        v["Experimental"] = json!(true);
    }
    v
}

pub fn info_json() -> Result<Value> {
    let all = container::list_all()?;
    let running = all.iter().filter(|c| c.running() && !c.state.paused).count();
    let paused = all.iter().filter(|c| c.running() && c.state.paused).count();
    let images = image::list().map(|l| l.len()).unwrap_or(0);
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default().trim().to_string();
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_string();
    let os = std::fs::read_to_string("/etc/os-release")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME=").map(|v| v.trim_matches('"').to_string()))
        .unwrap_or_else(|| "Linux".into());
    let ncpu = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let mut v = json!({
        "ID": util::random_id_stable("fast-docker", &hostname),
        "Containers": all.len(),
        "ContainersRunning": running,
        "ContainersPaused": paused,
        "ContainersStopped": all.len() - running - paused,
        "Images": images,
        "Driver": "overlayfs",
        "DriverStatus": [["driver-type", "io.containerd.snapshotter.v1"]],
        "Plugins": {"Volume": ["local"], "Network": ["bridge", "host", "null"], "Log": crate::logdrivers::DRIVERS},
        "MemoryLimit": true,
        "SwapLimit": true,
        "CpuCfsPeriod": true,
        "CpuCfsQuota": true,
        "CPUShares": true,
        "CPUSet": true,
        "PidsLimit": true,
        "IPv4Forwarding": true,
        "Debug": false,
        "NFd": std::fs::read_dir("/proc/self/fd").map(|d| d.count()).unwrap_or(0),
        "OomKillDisable": false,
        "NGoroutines": 0,
        "SystemTime": util::rfc3339(util::now_nanos()),
        "LoggingDriver": "json-file",
        "CgroupDriver": "cgroupfs",
        "CgroupVersion": "2",
        "NEventsListener": 0,
        "KernelVersion": kernel,
        "OperatingSystem": os,
        "OSVersion": "",
        "OSType": "linux",
        "Architecture": std::env::consts::ARCH,
        "IndexServerAddress": "https://index.docker.io/v1/",
        "RegistryConfig": {"IndexConfigs": {}, "InsecureRegistryCIDRs": ["127.0.0.0/8"], "Mirrors": []},
        "NCPU": ncpu,
        "MemTotal": crate::cgroup::host_memory(),
        "DockerRootDir": util::root(),
        "Name": hostname,
        "Labels": [],
        "ExperimentalBuild": experimental(),
        "ServerVersion": VERSION,
        "Runtimes": {"fast-docker": {"path": "fast-docker"}},
        "DefaultRuntime": "fast-docker",
        "Swarm": crate::swarm::info_json(),
        "LiveRestoreEnabled": true,
        "Isolation": "",
        "InitBinary": "docker-init",
        "SecurityOptions": ["name=seccomp,profile=builtin", "name=cgroupns"],
        "Warnings": [],
        "CDISpecDirs": [],
        "Containerd": null,
        "GenericResources": null,
        "HttpProxy": "",
        "HttpsProxy": "",
        "NoProxy": "",
        "ContainerdCommit": {"ID": ""},
        "RuncCommit": {"ID": ""},
        "InitCommit": {"ID": ""},
    });
    if !crate::inspect::api_at_least(49) {
        for k in ["ContainerdCommit", "RuncCommit", "InitCommit"] {
            v[k]["Expected"] = json!("");
        }
    } else {
        v["FirewallBackend"] = json!({"Driver": "iptables", "Info": [["EnableUserlandProxy", "false"]]});
    }
    if !crate::inspect::api_at_least(50) {
        v["BridgeNfIptables"] = json!(true);
        v["BridgeNfIp6tables"] = json!(true);
    }
    Ok(v)
}

fn client_version() -> Value {
    json!({"Version": VERSION, "ApiVersion": API_VERSION, "Os": "linux", "Arch": image::host_platform().0, "GoVersion": "rust", "GitCommit": "fast-docker", "Context": engine::context_name()})
}

fn print_client_version() {
    println!("Client:");
    println!(" Version:           {}", VERSION);
    println!(" API version:       {}", API_VERSION);
    println!(" OS/Arch:           linux/{}", image::host_platform().0);
    println!(" Context:           {}\n", engine::context_name());
}

fn cmd_version(fmt: Option<String>) -> Result<i32> {
    let server = version_json();
    let v = json!({
        "Client": client_version(),
        "Server": server,
    });
    if let Some(f) = fmt {
        println!("{}", format::Template::new(&f)?.render(&v)?);
        return Ok(0);
    }
    print_client_version();
    println!("Server: fast-docker Engine (daemonless)");
    println!(" Engine:");
    println!("  Version:          {}", VERSION);
    let (major, minor) = crate::api::MIN_API_VERSION;
    println!("  API version:      {} (minimum version {}.{})", API_VERSION, major, minor);
    println!("  OS/Arch:          linux/{}", server["Arch"].as_str().unwrap_or_default());
    println!("  Kernel:           {}", server["KernelVersion"].as_str().unwrap_or_default());
    Ok(0)
}

fn cmd_info(fmt: Option<String>) -> Result<i32> {
    let v = info_json()?;
    if let Some(f) = fmt {
        println!("{}", format::Template::new(&f)?.render(&v)?);
        return Ok(0);
    }
    println!("Client:\n Version:    {}\n Context:    {}\n", VERSION, engine::context_name());
    println!("Server:");
    println!(" Containers: {}", v["Containers"]);
    println!("  Running: {}", v["ContainersRunning"]);
    println!("  Paused: {}", v["ContainersPaused"]);
    println!("  Stopped: {}", v["ContainersStopped"]);
    println!(" Images: {}", v["Images"]);
    println!(" Server Version: {}", VERSION);
    println!(" Storage Driver: overlayfs\n  driver-type: io.containerd.snapshotter.v1");
    println!(" Logging Driver: json-file");
    println!(" Cgroup Driver: cgroupfs");
    println!(" Cgroup Version: 2");
    println!(" Plugins:\n  Volume: local\n  Network: bridge host null\n  Log: json-file none");
    let sw = crate::swarm::info_json();
    println!(" Swarm: {}", sw["LocalNodeState"].as_str().unwrap_or("inactive"));
    if sw["LocalNodeState"] == "active" {
        let manager = sw["ControlAvailable"].as_bool().unwrap_or(false);
        println!("  NodeID: {}\n  Is Manager: {}", sw["NodeID"].as_str().unwrap_or_default(), manager);
        if manager {
            let c = &sw["Cluster"];
            let spec = &c["Spec"];
            let pools: String = c["DefaultAddrPool"].as_array().map(|a| a.iter().filter_map(|p| p.as_str()).map(|p| format!("{}  ", p)).collect()).unwrap_or_default();
            let secs = |v: &Value| v.as_i64().unwrap_or(0) / 1_000_000_000;
            println!("  ClusterID: {}\n  Managers: {}\n  Nodes: {}", c["ID"].as_str().unwrap_or_default(), sw["Managers"], sw["Nodes"]);
            println!("  Default Address Pool: {}\n  SubnetSize: {}", pools, c["SubnetSize"]);
            if c["DataPathPort"].as_u64().unwrap_or(0) > 0 {
                println!("  Data Path Port: {}", c["DataPathPort"]);
            }
            println!("  Orchestration:\n   Task History Retention Limit: {}", spec["Orchestration"]["TaskHistoryRetentionLimit"].as_i64().unwrap_or(0));
            println!("  Raft:\n   Snapshot Interval: {}", spec["Raft"]["SnapshotInterval"].as_u64().unwrap_or(0));
            if let Some(k) = spec["Raft"]["KeepOldSnapshots"].as_u64() {
                println!("   Number of Old Snapshots to Retain: {}", k);
            }
            println!("   Heartbeat Tick: {}\n   Election Tick: {}", spec["Raft"]["HeartbeatTick"].as_u64().unwrap_or(0), spec["Raft"]["ElectionTick"].as_u64().unwrap_or(0));
            println!("  Dispatcher:\n   Heartbeat Period: {}", util::human_duration(secs(&spec["Dispatcher"]["HeartbeatPeriod"])));
            println!("  CA Configuration:\n   Expiry Duration: {}\n   Force Rotate: {}", util::human_duration(secs(&spec["CAConfig"]["NodeCertExpiry"])), spec["CAConfig"]["ForceRotate"].as_u64().unwrap_or(0));
            println!("  Autolock Managers: {}\n  Root Rotation In Progress: {}", spec["EncryptionConfig"]["AutoLockManagers"].as_bool().unwrap_or(false), c["RootRotationInProgress"].as_bool().unwrap_or(false));
        }
        println!("  Node Address: {}", sw["NodeAddr"].as_str().unwrap_or_default());
        let mut managers: Vec<String> = sw["RemoteManagers"].as_array().cloned().unwrap_or_default().iter().filter_map(|m| m["Addr"].as_str().map(String::from)).collect();
        managers.sort();
        if !managers.is_empty() {
            println!("  Manager Addresses:");
            for m in managers {
                println!("   {}", m);
            }
        }
    }
    println!(" Runtimes: fast-docker\n Default Runtime: fast-docker\n Init Binary: docker-init");
    println!(" Security Options:\n  seccomp\n   Profile: builtin\n  cgroupns");
    println!(" Kernel Version: {}", v["KernelVersion"].as_str().unwrap_or_default());
    println!(" Operating System: {}", v["OperatingSystem"].as_str().unwrap_or_default());
    println!(" OSType: linux");
    println!(" Architecture: {}", v["Architecture"].as_str().unwrap_or_default());
    println!(" CPUs: {}", v["NCPU"]);
    println!(" Total Memory: {}", util::human_bytes_binary(v["MemTotal"].as_u64().unwrap_or(0)));
    println!(" Name: {}", v["Name"].as_str().unwrap_or_default());
    println!(" Docker Root Dir: {}", util::root().display());
    println!(" Live Restore Enabled: true");
    Ok(0)
}

fn net_io(pid: i32) -> (u64, u64) {
    let s = std::fs::read_to_string(format!("/proc/{}/net/dev", pid)).unwrap_or_default();
    let mut rx = 0;
    let mut tx = 0;
    for line in s.lines().skip(2) {
        let (name, rest) = match line.split_once(':') {
            Some(x) => x,
            None => continue,
        };
        if name.trim() == "lo" {
            continue;
        }
        let f: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        if f.len() >= 9 {
            rx += f[0];
            tx += f[8];
        }
    }
    (rx, tx)
}

pub fn stats_row(c: &Container, prev: Option<(u64, std::time::Instant)>, no_trunc: bool) -> (Value, (u64, std::time::Instant)) {
    let s = crate::cgroup::stats(&c.id);
    let now = std::time::Instant::now();
    let ncpu = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
    let cpu = match prev {
        Some((u, t)) => {
            let dt = now.duration_since(t).as_micros() as f64;
            if dt > 0.0 {
                (s.cpu_usage_usec.saturating_sub(u)) as f64 / dt * 100.0
            } else {
                0.0
            }
        }
        None => 0.0,
    };
    let _ = ncpu;
    let (rx, tx) = if c.running() { net_io(c.state.pid) } else { (0, 0) };
    let mem_pct = if s.mem_limit > 0 { s.mem_usage as f64 / s.mem_limit as f64 * 100.0 } else { 0.0 };
    let v = json!({
        "Container": if no_trunc { c.id.clone() } else { c.id[..12].to_string() },
        "ID": if no_trunc { c.id.clone() } else { c.id[..12].to_string() },
        "Name": c.name,
        "CPUPerc": format!("{:.2}%", cpu),
        "MemUsage": format!("{} / {}", util::human_bytes_binary(s.mem_usage), util::human_bytes_binary(s.mem_limit)),
        "MemPerc": format!("{:.2}%", mem_pct),
        "NetIO": format!("{} / {}", util::human_size(rx), util::human_size(tx)),
        "BlockIO": format!("{} / {}", util::human_size(s.io_read), util::human_size(s.io_write)),
        "PIDs": s.pids.to_string(),
    });
    (v, (s.cpu_usage_usec, now))
}

const STATS_HEADERS: [(&str, &str); 9] = [
    ("Container", "CONTAINER"),
    ("ID", "CONTAINER ID"),
    ("Name", "NAME"),
    ("CPUPerc", "CPU %"),
    ("MemUsage", "MEM USAGE / LIMIT"),
    ("MemPerc", "MEM %"),
    ("NetIO", "NET I/O"),
    ("BlockIO", "BLOCK I/O"),
    ("PIDs", "PIDS"),
];

fn cmd_stats(all: bool, no_stream: bool, no_trunc: bool, fmt: Option<String>, names: Vec<String>) -> Result<i32> {
    let pick = || -> Result<Vec<Container>> {
        Ok(if names.is_empty() {
            container::list_all()?.into_iter().filter(|c| all || c.running()).collect()
        } else {
            names.iter().map(|n| container::find(n)).collect::<Result<Vec<_>>>()?
        })
    };
    stats_loop(pick, no_stream, no_trunc, fmt)
}

/// The `stats` display: `pick` chooses the containers again on every refresh,
/// so containers that start later appear (`compose stats` shares this).
pub fn stats_loop(pick: impl Fn() -> Result<Vec<Container>>, no_stream: bool, no_trunc: bool, fmt: Option<String>) -> Result<i32> {
    let mut prev: BTreeMap<String, (u64, std::time::Instant)> = BTreeMap::new();
    for c in pick()? {
        let (_, p) = stats_row(&c, None, no_trunc);
        prev.insert(c.id.clone(), p);
    }
    loop {
        std::thread::sleep(std::time::Duration::from_millis(if no_stream { 500 } else { 1000 }));
        let mut rows = Vec::new();
        for c in pick()? {
            let (v, p) = stats_row(&c, prev.get(&c.id).copied(), no_trunc);
            prev.insert(c.id.clone(), p);
            rows.push(v);
        }
        if !show_stats(&rows, no_stream, fmt.as_deref())? {
            return Ok(0);
        }
    }
}

pub fn show_stats(rows: &[Value], no_stream: bool, fmt: Option<&str>) -> Result<bool> {
    let f = fmt.unwrap_or("table {{.ID}}\t{{.Name}}\t{{.CPUPerc}}\t{{.MemUsage}}\t{{.MemPerc}}\t{{.NetIO}}\t{{.BlockIO}}\t{{.PIDs}}");
    let out = format::list_output(f, rows, &STATS_HEADERS, fmt.is_none().then_some("No containers to monitor. Try fast-docker ps -a."))?;
    if no_stream {
        print!("{}", out);
        return Ok(false);
    }
    print!("\x1b[2J\x1b[H{}", out);
    if fmt.is_none() && format::terminal_size(1).is_some_and(|(_, height)| height > 0 && out.lines().count() >= height) {
        println!("Ctrl+C, then rerun with --no-stream.");
    }
    let _ = std::io::stdout().flush();
    Ok(true)
}

const DF_HEADERS: [(&str, &str); 5] = [("Type", "TYPE"), ("TotalCount", "TOTAL"), ("Active", "ACTIVE"), ("Size", "SIZE"), ("Reclaimable", "RECLAIMABLE")];
const DF_IMAGE_HEADERS: [(&str, &str); 10] = [
    ("Repository", "REPOSITORY"),
    ("Tag", "TAG"),
    ("ID", "IMAGE ID"),
    ("Digest", "DIGEST"),
    ("CreatedSince", "CREATED"),
    ("CreatedAt", "CREATED AT"),
    ("Size", "SIZE"),
    ("SharedSize", "SHARED SIZE"),
    ("UniqueSize", "UNIQUE SIZE"),
    ("Containers", "CONTAINERS"),
];
const DF_VOLUME_HEADERS: [(&str, &str); 6] = [("Name", "VOLUME NAME"), ("Links", "LINKS"), ("Size", "SIZE"), ("Driver", "DRIVER"), ("Scope", "SCOPE"), ("Mountpoint", "MOUNTPOINT")];
const DF_CACHE_HEADERS: [(&str, &str); 8] = [
    ("ID", "CACHE ID"),
    ("CacheType", "CACHE TYPE"),
    ("Size", "SIZE"),
    ("CreatedSince", "CREATED"),
    ("LastUsedSince", "LAST USED"),
    ("UsageCount", "USAGE"),
    ("Shared", "SHARED"),
    ("Description", "DESCRIPTION"),
];

/// `2026-12-09 14:28:12 +0000 UTC`, the docker CLI's `CreatedAt` rendering.
fn go_time(nanos: i128) -> String {
    let t = util::rfc3339(nanos);
    format!("{} {} +0000 UTC", &t[..10], &t[11..19])
}

/// Reclaimable space as the docker CLI shows it: with its share of the total
/// when the total is known.
fn reclaimable(reclaim: u64, total: u64, with_percent: bool) -> String {
    if with_percent && total > 0 {
        format!("{} ({}%)", util::human_size_prec(reclaim, 4), reclaim * 100 / total)
    } else {
        util::human_size_prec(reclaim, 4)
    }
}

fn df_items(df: &Value, key: &str) -> Vec<Value> {
    df[key].as_array().cloned().unwrap_or_default()
}

/// The `system df` summary rows from a `GET /system/df` body, with the totals
/// the API's usage summaries report (`df_usage`), so this CLI and a docker CLI
/// on fast-docker's API agree.
pub fn df_summary(df: &Value) -> Vec<Value> {
    let n = |v: &Value, k: &str| v[k].as_i64().unwrap_or(0);
    let images = df_items(df, "Images");
    let layers = df["LayersSize"].as_u64().unwrap_or(0);
    // What removing the unused images frees: their layers no other image
    // shares. (The `GET /system/df` `ImageUsage` summary uses the same rule.)
    let img_reclaim: u64 = images.iter().filter(|i| n(i, "Containers") == 0 && n(i, "SharedSize") != -1).map(|i| (n(i, "Size") - n(i, "SharedSize")).max(0) as u64).sum::<u64>().min(layers);

    let containers = df_items(df, "Containers");
    let active = |c: &Value| matches!(c["State"].as_str(), Some("running" | "paused" | "restarting"));
    let c_total: u64 = containers.iter().map(|c| c["SizeRw"].as_u64().unwrap_or(0)).sum();
    let c_reclaim: u64 = containers.iter().filter(|c| !active(c)).map(|c| c["SizeRw"].as_u64().unwrap_or(0)).sum();

    let volumes = df_items(df, "Volumes");
    let links = |v: &Value| v["UsageData"]["RefCount"].as_i64().unwrap_or(0);
    let vsize = |v: &Value| v["UsageData"]["Size"].as_i64().unwrap_or(0).max(0) as u64;
    let v_total: u64 = volumes.iter().map(vsize).sum();
    let v_reclaim: u64 = volumes.iter().filter(|v| links(v) == 0).map(vsize).sum();

    let cache = df_items(df, "BuildCache");
    let shared = |b: &Value| b["Shared"].as_bool().unwrap_or(false);
    let in_use = |b: &Value| b["InUse"].as_bool().unwrap_or(false);
    let b_total: u64 = cache.iter().filter(|b| !shared(b)).map(|b| b["Size"].as_u64().unwrap_or(0)).sum();
    let b_in_use: u64 = cache.iter().filter(|b| in_use(b) && !shared(b)).map(|b| b["Size"].as_u64().unwrap_or(0)).sum();

    let row = |ty: &str, total: usize, active: usize, size: u64, reclaim: String| {
        json!({"Type": ty, "TotalCount": total.to_string(), "Active": active.to_string(), "Size": util::human_size_prec(size, 4), "Reclaimable": reclaim})
    };
    vec![
        row("Images", images.len(), images.iter().filter(|i| n(i, "Containers") > 0).count(), layers, reclaimable(img_reclaim, layers, true)),
        row("Containers", containers.len(), containers.iter().filter(|c| active(c)).count(), c_total, reclaimable(c_reclaim, c_total, true)),
        row("Local Volumes", volumes.len(), volumes.iter().filter(|v| links(v) > 0).count(), v_total, reclaimable(v_reclaim, v_total, true)),
        row("Build Cache", cache.len(), cache.iter().filter(|b| in_use(b)).count(), b_total, reclaimable(b_total.saturating_sub(b_in_use), b_total, false)),
    ]
}

/// The per-object rows of `system df -v`: images, containers, volumes and
/// build cache records. `trunc` shortens IDs as the table does.
#[allow(clippy::type_complexity)]
fn df_verbose_rows(df: &Value, trunc: bool) -> Result<(Vec<Value>, Vec<Value>, Vec<Value>, Vec<Value>)> {
    let short = |id: &str| if trunc { id.trim_start_matches("sha256:").chars().take(12).collect() } else { id.to_string() };
    let images: Vec<Value> = df_items(df, "Images")
        .iter()
        .map(|i| {
            let tag = i["RepoTags"].as_array().and_then(|t| t.first()).and_then(Value::as_str).filter(|t| *t != "<none>:<none>");
            let (repo, tag) = tag.and_then(|t| t.rsplit_once(':')).filter(|(_, t)| !t.contains('/')).unwrap_or(("<none>", "<none>"));
            let digest = i["RepoDigests"].as_array().and_then(|d| d.first()).and_then(Value::as_str).and_then(|d| d.split_once('@')).map(|(_, d)| d.to_string()).unwrap_or_default();
            let size = i["Size"].as_i64().unwrap_or(0);
            let shared = i["SharedSize"].as_i64().unwrap_or(0);
            let created = i["Created"].as_i64().unwrap_or(0) as i128 * 1_000_000_000;
            json!({
                "Repository": repo,
                "Tag": tag,
                "ID": short(i["Id"].as_str().unwrap_or_default()),
                "Digest": digest,
                "CreatedSince": util::ago(created),
                "CreatedAt": go_time(created),
                "Size": util::human_size_prec(size.max(0) as u64, 3),
                "SharedSize": if shared == -1 { "N/A".to_string() } else { util::human_size_prec(shared.max(0) as u64, 4) },
                "UniqueSize": if shared == -1 { "N/A".to_string() } else { util::human_size_prec((size - shared).max(0) as u64, 4) },
                "Containers": i["Containers"].as_i64().unwrap_or(0).to_string(),
            })
        })
        .collect();
    let remote_rows = || -> Vec<Value> { df_items(df, "Containers").iter().map(|c| remote::ps_row(c, !trunc)).collect() };
    let sizes: std::collections::BTreeMap<String, u64> = df_items(df, "Containers").iter().map(|c| (c["Id"].as_str().unwrap_or_default().to_string(), c["SizeRw"].as_u64().unwrap_or(0))).collect();
    let mut containers = Vec::new();
    for (id, size) in &sizes {
        let Some(c) = engine::remote().is_none().then(|| container::find(id).ok()).flatten() else { continue };
        let fields: Vec<String> = PS_HEADERS.iter().map(|(k, _)| k.to_string()).filter(|k| k != "Size").collect();
        let mut row = ps_row(&c, !trunc, Some(&fields));
        row["Size"] = json!(util::human_size_prec(*size, 3));
        containers.push((c.created, row));
    }
    containers.sort_by_key(|c| std::cmp::Reverse(c.0));
    let containers = if engine::remote().is_some() { remote_rows() } else { containers.into_iter().map(|(_, r)| r).collect() };
    let volumes = df_items(df, "Volumes")
        .iter()
        .map(|v| {
            let size = v["UsageData"]["Size"].as_i64().unwrap_or(-1);
            json!({
                "Name": v["Name"],
                "Driver": v["Driver"],
                "Scope": v["Scope"],
                "Mountpoint": v["Mountpoint"],
                "Labels": v["Labels"].as_object().map(|l| l.iter().map(|(k, x)| format!("{}={}", k, x.as_str().unwrap_or_default())).collect::<Vec<_>>().join(",")).unwrap_or_default(),
                "Links": v["UsageData"]["RefCount"].as_i64().unwrap_or(0).to_string(),
                "Size": if size < 0 { "N/A".to_string() } else { util::human_size_prec(size as u64, 3) },
            })
        })
        .collect();
    let when = |v: &Value| util::parse_rfc3339(v.as_str().unwrap_or_default()).map(util::ago).unwrap_or_default();
    let cache = df_items(df, "BuildCache")
        .iter()
        .map(|b| {
            json!({
                "ID": short(b["ID"].as_str().unwrap_or_default()),
                "CacheType": b["Type"],
                "Size": util::human_size_prec(b["Size"].as_u64().unwrap_or(0), 3),
                "CreatedSince": when(&b["CreatedAt"]),
                "CreatedAt": b["CreatedAt"],
                "LastUsedSince": when(&b["LastUsedAt"]),
                "LastUsedAt": b["LastUsedAt"],
                "UsageCount": b["UsageCount"].as_i64().unwrap_or(0).to_string(),
                "Shared": b["Shared"].as_bool().unwrap_or(false).to_string(),
                "InUse": b["InUse"].as_bool().unwrap_or(false).to_string(),
                "Description": b["Description"],
            })
        })
        .collect();
    Ok((images, containers, volumes, cache))
}

fn cmd_df(verbose: bool, fmt: Option<&str>) -> Result<i32> {
    show_df(&crate::api::system_df(&[])?, verbose, fmt)
}

fn show_df(df: &Value, verbose: bool, fmt: Option<&str>) -> Result<i32> {
    let json_format = matches!(fmt, Some("json") | Some("{{json .}}"));
    if !verbose {
        let f = match fmt {
            None | Some("") | Some("table") => "table {{.Type}}\t{{.TotalCount}}\t{{.Active}}\t{{.Size}}\t{{.Reclaimable}}",
            Some(_) if json_format => "json",
            Some(f) => f,
        };
        print!("{}", format::list_output(f, &df_summary(df), &DF_HEADERS, fmt.is_none().then_some("No disk usage data."))?);
        return Ok(0);
    }
    let table = matches!(fmt, None | Some("") | Some("table"));
    let (images, containers, volumes, cache) = df_verbose_rows(df, table)?;
    if !table {
        let all = json!({"Images": images, "Containers": containers, "Volumes": volumes, "BuildCache": cache});
        if json_format {
            println!("{}", serde_json::to_string(&all)?);
        } else {
            println!("{}", format::Template::new(fmt.unwrap_or_default())?.render(&all)?);
        }
        return Ok(0);
    }
    let mut out = String::from("Images space usage:\n\n");
    out += &format::list_output("table {{.Repository}}\t{{.Tag}}\t{{.ID}}\t{{.CreatedSince}}\t{{.Size}}\t{{.SharedSize}}\t{{.UniqueSize}}\t{{.Containers}}", &images, &DF_IMAGE_HEADERS, fmt.is_none().then_some("None."))?;
    out += "\nContainers space usage:\n\n";
    let mut c_headers = PS_HEADERS.to_vec();
    c_headers.push(("LocalVolumes", "LOCAL VOLUMES"));
    out += &format::list_output("table {{.ID}}\t{{.Image}}\t{{.Command}}\t{{.LocalVolumes}}\t{{.Size}}\t{{.RunningFor}}\t{{.Status}}\t{{.Names}}", &containers, &c_headers, fmt.is_none().then_some("None."))?;
    out += "\nLocal Volumes space usage:\n\n";
    out += &format::list_output("table {{.Name}}\t{{.Links}}\t{{.Size}}", &volumes, &DF_VOLUME_HEADERS, fmt.is_none().then_some("None."))?;
    let builder: u64 = df_items(df, "BuildCache").iter().filter(|b| !b["Shared"].as_bool().unwrap_or(false)).map(|b| b["Size"].as_u64().unwrap_or(0)).sum();
    out += &format!("\nBuild cache usage: {}\n\n", util::human_size_prec(builder, 4));
    out += &format::list_output("table {{.ID}}\t{{.CacheType}}\t{{.Size}}\t{{.CreatedSince}}\t{{.LastUsedSince}}\t{{.UsageCount}}\t{{.Shared}}", &cache, &DF_CACHE_HEADERS, fmt.is_none().then_some("None."))?;
    print!("{}", out);
    Ok(0)
}

fn cmd_builder(cmd: BuilderCmd) -> Result<i32> {
    match cmd {
        BuilderCmd::Prune { all: _, force: _, filter, keep_storage } => {
            let keep = keep_storage.as_deref().map(util::parse_bytes).transpose()?.unwrap_or(0).max(0) as u64;
            let p = crate::build::CachePrune::from_filters(&filters::Filters::from_cli(&filter)?, keep)?;
            let (deleted, freed) = crate::build::prune_cache(&p)?;
            if !deleted.is_empty() {
                println!("Deleted build cache objects:\n{}\n", deleted.join("\n"));
            }
            println!("Total reclaimed space: {}", util::human_size_prec(freed, 4));
            Ok(0)
        }
        BuilderCmd::Du { verbose, filter } => {
            // Same selection as `builder prune --filter`, so `du` previews what
            // a prune with those filters would remove.
            let p = crate::build::CachePrune::from_filters(&filters::Filters::from_cli(&filter)?, 0)?;
            show_cache(crate::build::cache_records().into_iter().filter(|r| p.matches(r)).collect(), verbose)
        }
    }
}

fn show_cache(mut records: Vec<Value>, verbose: bool) -> Result<i32> {
    records.sort_by(|a, b| b["Size"].as_u64().cmp(&a["Size"].as_u64()).then_with(|| a["ID"].as_str().cmp(&b["ID"].as_str())));
    let total: u64 = records.iter().map(|r| r["Size"].as_u64().unwrap_or(0)).sum();
    let when = |v: &Value| util::parse_rfc3339(v.as_str().unwrap_or_default()).map(util::ago).unwrap_or_default();
    if verbose {
        for r in &records {
            let rows = vec![
                vec!["ID:".to_string(), format::to_text(&r["ID"])],
                vec!["Created at:".into(), format::to_text(&r["CreatedAt"])],
                vec!["Mutable:".into(), "false".into()],
                vec!["Reclaimable:".into(), (!r["InUse"].as_bool().unwrap_or(false)).to_string()],
                vec!["Shared:".into(), r["Shared"].as_bool().unwrap_or(false).to_string()],
                vec!["Size:".into(), util::human_size_prec(r["Size"].as_u64().unwrap_or(0), 4)],
                vec!["Description:".into(), format::to_text(&r["Description"])],
                vec!["Usage count:".into(), format::to_text(&r["UsageCount"])],
                vec!["Last used:".into(), when(&r["LastUsedAt"])],
                vec!["Type:".into(), format::to_text(&r["Type"])],
            ];
            println!("{}", format::tabwrite(&rows));
        }
    } else {
        let mut rows = vec![vec!["ID".to_string(), "RECLAIMABLE".into(), "SIZE".into(), "LAST ACCESSED".into()]];
        for r in &records {
            rows.push(vec![format::to_text(&r["ID"]), (!r["InUse"].as_bool().unwrap_or(false)).to_string(), util::human_size_prec(r["Size"].as_u64().unwrap_or(0), 4), when(&r["LastUsedAt"])]);
        }
        print!("{}", format::tabwrite(&rows));
    }
    print!("{}", format::tabwrite(&[vec!["Reclaimable:".to_string(), util::human_size_prec(total, 4)], vec!["Total:".into(), util::human_size_prec(total, 4)]]));
    Ok(0)
}

fn cmd_top(name: &str) -> Result<i32> {
    let c = container::find(name)?;
    if !c.running() {
        bail!("container {} is not running", c.id);
    }
    let mut rows = vec![vec!["UID".to_string(), "PID".into(), "PPID".into(), "C".into(), "STIME".into(), "TTY".into(), "TIME".into(), "CMD".into()]];
    let mut pids = crate::cgroup::pids(&c.id);
    pids.sort();
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64;
    for pid in pids {
        let status = std::fs::read_to_string(format!("/proc/{}/status", pid)).unwrap_or_default();
        let field = |k: &str| status.lines().find_map(|l| l.strip_prefix(k).map(|v| v.split_whitespace().next().unwrap_or("").to_string())).unwrap_or_default();
        let uid = field("Uid:");
        let user = passwd.lines().find_map(|l| {
            let p: Vec<&str> = l.split(':').collect();
            if p.len() > 2 && p[2] == uid { Some(p[0].to_string()) } else { None }
        }).unwrap_or(uid);
        let cmd = std::fs::read(format!("/proc/{}/cmdline", pid)).unwrap_or_default();
        let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ").trim().to_string();
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).unwrap_or_default();
        let fields: Vec<&str> = stat.rsplit_once(')').map(|(_, r)| r.split_whitespace().collect()).unwrap_or_default();
        let ticks = fields.get(11).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0) + fields.get(12).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        let secs = ticks / tick.max(1);
        rows.push(vec![
            user,
            pid.to_string(),
            field("PPid:"),
            "0".into(),
            "-".into(),
            "?".into(),
            format!("{:02}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60),
            cmd,
        ]);
    }
    print!("{}", format::tabwrite(&rows));
    Ok(0)
}

fn grant_privileges(name: &str, privileges: &Value) -> Result<bool> {
    println!("Plugin \"{}\" is requesting the following privileges:", name);
    for p in privileges.as_array().into_iter().flatten() {
        let vals: Vec<&str> = p["Value"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect();
        println!(" - {}: [{}]", p["Name"].as_str().unwrap_or_default(), vals.join(" "));
    }
    print!("Do you grant the above permissions? [y/N] ");
    std::io::stdout().flush()?;
    let mut ans = String::new();
    std::io::stdin().read_line(&mut ans)?;
    Ok(matches!(ans.trim(), "y" | "Y" | "yes"))
}

fn show_column(rows: &[Value], key: &str) -> Result<i32> {
    for r in rows {
        println!("{}", r[key].as_str().unwrap_or_default());
    }
    Ok(0)
}

fn show_plugins(rows: Vec<Value>, quiet: bool, fmt: Option<String>) -> Result<i32> {
    if quiet {
        return show_column(&rows, "ID");
    }
    let f = fmt.as_deref().unwrap_or("table {{.ID}}\t{{.Name}}\t{{.Description}}\t{{.Enabled}}");
    print!("{}", format::list_output(f, &rows, &[("ID", "ID"), ("Name", "NAME"), ("Description", "DESCRIPTION"), ("Enabled", "ENABLED"), ("PluginReference", "PLUGIN REFERENCE")], fmt.is_none().then_some("No matching plugins. See fast-docker plugin ls --help."))?);
    Ok(0)
}

fn show_networks(rows: Vec<Value>, quiet: bool, fmt: Option<String>) -> Result<i32> {
    if quiet {
        return show_column(&rows, "ID");
    }
    let f = fmt.as_deref().unwrap_or("table {{.ID}}\t{{.Name}}\t{{.Driver}}\t{{.Scope}}");
    print!("{}", format::list_output(f, &rows, &[("ID", "NETWORK ID"), ("Name", "NAME"), ("Driver", "DRIVER"), ("Scope", "SCOPE"), ("IPv6", "IPV6"), ("Internal", "INTERNAL"), ("CreatedAt", "CREATED"), ("Labels", "LABELS")], fmt.is_none().then_some("No matching networks. Try fast-docker network ls without filters."))?);
    Ok(0)
}

fn show_volumes(rows: Vec<Value>, quiet: bool, unfiltered: bool, fmt: Option<String>) -> Result<i32> {
    if quiet {
        return show_column(&rows, "Name");
    }
    let empty = if unfiltered { "No volumes. Try fast-docker volume create -h" } else { "No matches. Try fast-docker volume ls." };
    let f = fmt.as_deref().unwrap_or("table {{.Driver}}\t{{.Name}}");
    print!("{}", format::list_output(f, &rows, &format::VOLUME_HEADERS, fmt.is_none().then_some(empty))?);
    Ok(0)
}

fn cmd_plugin(cmd: PluginCmd) -> Result<i32> {
    use crate::managed;
    match cmd {
        PluginCmd::Install { grant, alias, disable, remote, settings } => {
            let privs = managed::fetch_privileges(&remote)?;
            if !privs.is_empty() && !grant && !grant_privileges(&remote, &json!(privs))? {
                bail!("plugin privileges have not been granted");
            }
            let mut out = std::io::stdout();
            let p = managed::install(&remote, alias.as_deref(), &settings, &mut out)?;
            if !disable {
                managed::enable(&p.name, std::time::Duration::from_secs(30))?;
            }
            println!("Installed plugin {}", remote);
            Ok(0)
        }
        PluginCmd::Create { name, context } => {
            let p = managed::create(&name, std::path::Path::new(&context))?;
            println!("{}", p.name);
            Ok(0)
        }
        PluginCmd::Enable { timeout, name } => {
            managed::enable(&name, std::time::Duration::from_secs(timeout))?;
            println!("{}", name);
            Ok(0)
        }
        PluginCmd::Disable { force, name } => {
            managed::disable(&name, force)?;
            println!("{}", name);
            Ok(0)
        }
        PluginCmd::Rm { force, names } => {
            let mut code = 0;
            for n in names {
                match managed::remove(&n, force) {
                    Ok(()) => println!("{}", n),
                    Err(e) => {
                        eprintln!("Error response from daemon: {:#}", e);
                        code = 1;
                    }
                }
            }
            Ok(code)
        }
        PluginCmd::Ls { quiet, no_trunc, format: fmt, filter } => {
            let rows: Vec<Value> = managed::list()
                .into_iter()
                .filter(|p| filter.iter().all(|f| match f.split_once('=') {
                    Some(("enabled", v)) => p.enabled.to_string() == v,
                    Some(("capability", v)) => p.config["Interface"]["Types"].as_array().map(|a| a.iter().any(|t| t.as_str().map(|t| t.to_lowercase().contains(&v.to_lowercase())).unwrap_or(false))).unwrap_or(false),
                    _ => true,
                }))
                .map(|p| json!({
                    "ID": if no_trunc { p.id.clone() } else { p.id[..12].to_string() },
                    "Name": p.short_name(),
                    "Description": p.config["Description"].as_str().unwrap_or_default(),
                    "Enabled": p.enabled.to_string(),
                    "PluginReference": p.reference,
                }))
                .collect();
            show_plugins(rows, quiet, fmt)
        }
        PluginCmd::Inspect { format: fmt, names } => {
            let mut out = Vec::new();
            let mut code = 0;
            for n in names {
                match managed::find(&n) {
                    Ok(p) => out.push(managed::inspect(&p)),
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        code = 1;
                    }
                }
            }
            print_inspect(&out, fmt.as_deref())?;
            Ok(code)
        }
        PluginCmd::Set { name, settings } => {
            managed::set(&name, &settings)?;
            Ok(0)
        }
        PluginCmd::Push { name } => {
            managed::push(&name, &mut std::io::stdout())?;
            Ok(0)
        }
    }
}

fn cmd_network(cmd: NetworkCmd) -> Result<i32> {
    match cmd {
        NetworkCmd::Create { driver, subnet, gateway, internal, ipv6, ipam_driver, label, opt, attachable, ingress, name } => {
            let n = network::create(&name, network::CreateNet { subnets: subnet, gateways: gateway, internal, ipv6, labels: parse_labels(&label), driver, options: parse_labels(&opt), ipam_driver: ipam_driver.unwrap_or_default(), attachable, ingress })?;
            println!("{}", n.id);
            Ok(0)
        }
        NetworkCmd::Ls { quiet, format: fmt, filter, no_trunc } => {
            let filter = filters::NetworkFilter::compile(filters::Filters::from_cli(&filter)?)?;
            let used: HashSet<String> = if filter.needs_used() { container::list_all()?.into_iter().flat_map(|c| c.network_names()).collect() } else { HashSet::new() };
            let rows: Vec<Value> = network::list()?
                .into_iter()
                .filter(|n| filter.matches(n, &used))
                .map(|n| json!({
                    "ID": if no_trunc { n.id.clone() } else { n.id[..12].to_string() },
                    "Name": n.name, "Driver": n.driver, "Scope": n.scope(), "IPv6": "false", "Internal": n.internal.to_string(),
                    "CreatedAt": util::rfc3339(n.created), "Labels": n.labels.iter().map(|(k, v)| format!("{}={}", k, v)).collect::<Vec<_>>().join(","),
                }))
                .collect();
            show_networks(rows, quiet, fmt)
        }
        NetworkCmd::Rm { names, .. } => {
            let mut code = 0;
            for n in names {
                match network::remove(&n) {
                    Ok(()) => println!("{}", n),
                    Err(e) => {
                        eprintln!("Error response from daemon: {}", e);
                        code = 1;
                    }
                }
            }
            Ok(code)
        }
        NetworkCmd::Inspect { format: fmt, names } => {
            let mut out = Vec::new();
            let mut code = 0;
            for n in names {
                match network::find(&n).and_then(|nw| inspect::network(&nw)) {
                    Ok(value) => out.push(value),
                    Err(e) => {
                        eprintln!("Error response from daemon: {}", e);
                        code = 1;
                    }
                }
            }
            print_inspect(&out, fmt.as_deref())?;
            Ok(code)
        }
        NetworkCmd::Connect { alias, ip, ip6, network: net, container: cname } => {
            let n = network::find(&net)?;
            let c = container::find(&cname)?;
            network::connect(&c, &n, container::NetAttach { name: n.name.clone(), aliases: alias, ipv4: ip.unwrap_or_default(), ipv6: ip6.unwrap_or_default(), link_local: Vec::new() })?;
            Ok(0)
        }
        NetworkCmd::Disconnect { network: net, container: cname, .. } => {
            let n = network::find(&net)?;
            let c = container::find(&cname)?;
            network::disconnect(&c, &n)?;
            Ok(0)
        }
        NetworkCmd::Prune { filter, .. } => {
            let removed = ops::prune_networks(&prune_filter(&filter)?)?;
            if !removed.is_empty() {
                println!("Deleted Networks:\n{}", removed.join("\n"));
            }
            Ok(0)
        }
    }
}

fn cmd_volume(cmd: VolumeCmd) -> Result<i32> {
    match cmd {
        VolumeCmd::Create { name, name_flag, label, driver, opt } => {
            let name = name.or(name_flag).unwrap_or_else(util::random_id);
            ops::create_volume(&name, &driver, parse_labels(&opt), parse_labels(&label), false)?;
            println!("{}", name);
            Ok(0)
        }
        VolumeCmd::Ls { quiet, format: fmt, filter } => {
            let unfiltered = filter.is_empty();
            let filter = filters::VolumeFilter::compile(filters::Filters::from_cli(&filter)?)?;
            let rows: Vec<Value> = ops::filtered_volumes(&filter)?
                .into_iter()
                .map(|v| format::volume_row(&v.name, &v.driver, &ops::volume_mountpoint(&v), "local", v.labels.iter().map(|(k, x)| (k.as_str(), x.as_str()))))
                .collect();
            show_volumes(rows, quiet, unfiltered, fmt)
        }
        VolumeCmd::Rm { force, names } => {
            let mut code = 0;
            for n in names {
                match ops::remove_volume(&n, force) {
                    Ok(()) => println!("{}", n),
                    Err(e) => {
                        eprintln!("Error response from daemon: {}", e);
                        code = 1;
                    }
                }
            }
            Ok(code)
        }
        VolumeCmd::Inspect { format: fmt, names } => {
            let vols = ops::list_volumes();
            let mut out = Vec::new();
            let mut code = 0;
            for n in names {
                match vols.iter().find(|v| v.name == n) {
                    Some(v) => out.push(inspect::volume(v)),
                    None => {
                        eprintln!("Error response from daemon: get {}: no such volume", n);
                        code = 1;
                    }
                }
            }
            print_inspect(&out, fmt.as_deref())?;
            Ok(code)
        }
        VolumeCmd::Prune { all, filter, .. } => {
            let pf = filters::PruneFilter::compile(filters::Filters::from_cli(&filter)?, &["all"])?;
            let all = all || pf.filters().bool_value("all")?.unwrap_or(false);
            let (removed, freed) = ops::prune_volumes(all, &pf)?;
            if !removed.is_empty() {
                println!("Deleted Volumes:\n{}\n", removed.join("\n"));
            }
            println!("Total reclaimed space: {}", util::human_size(freed));
            Ok(0)
        }
    }
}

/// Volumes have no `until` filter, so the docker CLI refuses the combination
/// before anything is removed.
pub(crate) fn check_system_prune(volumes: bool, f: &filters::Filters) -> Result<()> {
    if volumes && !f.values("until").is_empty() {
        return Err(client_err("ERROR: The \"until\" filter is not supported with \"--volumes\""));
    }
    Ok(())
}

fn prune_filter(args: &[String]) -> Result<filters::PruneFilter> {
    filters::PruneFilter::compile(filters::Filters::from_cli(args)?, &[])
}

fn image_prune_lines(report: &[ops::ImagePruned]) -> Vec<String> {
    report
        .iter()
        .map(|e| match e {
            ops::ImagePruned::Untagged(t) => format!("untagged: {}", t),
            ops::ImagePruned::Deleted(id) => format!("deleted: {}", id),
        })
        .collect()
}

fn cmd_system(cmd: SystemCmd) -> Result<i32> {
    match cmd {
        SystemCmd::Prune { all, volumes, filter, .. } => {
            let pf = prune_filter(&filter)?;
            check_system_prune(volumes, pf.filters())?;
            let (c, f1) = ops::prune_containers(&pf)?;
            if !c.is_empty() {
                println!("Deleted Containers:\n{}\n", c.join("\n"));
            }
            let f3 = if volumes { ops::prune_volumes(false, &pf)?.1 } else { 0 };
            cmd_network(NetworkCmd::Prune { force: true, filter: filter.clone() })?;
            let (i, f2) = ops::prune_images(all, &pf)?;
            let i = image_prune_lines(&i);
            if !i.is_empty() {
                println!("Deleted Images:\n{}\n", i.join("\n"));
            }
            // Like docker, `system prune` also clears the build cache (all of
            // it with `-a`); its `until` filter applies there too.
            let mut cache_filter = filters::Filters::default();
            for u in pf.filters().values("until") {
                cache_filter.add("until", u);
            }
            let (cache, f4) = crate::build::prune_cache(&crate::build::CachePrune::from_filters(&cache_filter, 0)?)?;
            if !cache.is_empty() {
                println!("Deleted build cache objects:\n{}\n", cache.join("\n"));
            }
            println!("Total reclaimed space: {}", util::human_size(f1 + f2 + f3 + f4));
            Ok(0)
        }
        SystemCmd::Df { verbose, format: fmt } => cmd_df(verbose, fmt.as_deref()),
        SystemCmd::Info { format: fmt } => cmd_info(fmt),
        SystemCmd::Service { socket, authorization_plugin, experimental } => {
            EXPERIMENTAL.store(experimental, std::sync::atomic::Ordering::Relaxed);
            let socket = if crate::rootless::active() && socket == "/var/run/fast-docker.sock" {
                crate::rootless::runtime_dir().join("fast-docker.sock").to_string_lossy().to_string()
            } else {
                socket
            };
            crate::api::serve_with(&socket, authorization_plugin)
        }
        SystemCmd::Events { since, until, filter, format } => dispatch(Cmd::Events { since, until, filter, format }),
    }
}

fn show_search<'a>(found: impl Iterator<Item = &'a Value>, no_trunc: bool, fmt: Option<String>) -> Result<i32> {
    let rows: Vec<Value> = found
        .map(|r| {
            let desc = r["description"].as_str().unwrap_or_default().replace('\n', " ");
            let desc = if no_trunc || desc.chars().count() <= 45 { desc } else { format!("{}…", desc.chars().take(44).collect::<String>()) };
            json!({"Name": r["name"], "Description": desc, "StarCount": r["star_count"], "IsOfficial": if r["is_official"] == true { "[OK]" } else { "" }, "IsAutomated": if r["is_automated"] == true { "[OK]" } else { "" }})
        })
        .collect();
    let f = fmt.as_deref().unwrap_or("table {{.Name}}\t{{.Description}}\t{{.StarCount}}\t{{.IsOfficial}}");
    print!("{}", format::list_output(f, &rows, &[("Name", "NAME"), ("Description", "DESCRIPTION"), ("StarCount", "STARS"), ("IsOfficial", "OFFICIAL"), ("IsAutomated", "AUTOMATED")], fmt.is_none().then_some("No matches. Try another search term."))?);
    Ok(0)
}

fn event_printer(fmt: Option<&str>) -> Result<impl FnMut(&Value) -> bool> {
    let tpl = match fmt {
        Some("json") | Some("{{json .}}") | None => None,
        Some(t) => Some(format::Template::new(t)?),
    };
    let as_json = fmt.is_some() && tpl.is_none();
    let mut out = std::io::stdout();
    Ok(move |ev: &Value| {
        let line = match (&tpl, as_json) {
            (Some(t), _) => t.render(ev).unwrap_or_default(),
            (None, true) => ev.to_string(),
            (None, false) => crate::events::human(ev),
        };
        writeln!(out, "{}", line).and_then(|_| out.flush()).is_ok()
    })
}

fn dispatch(cmd: Cmd) -> Result<i32> {
    match cmd {
        Cmd::Run(a) => cmd_run(a, true),
        Cmd::Create(a) => cmd_run(a, false),
        Cmd::Start { checkpoint: Some(ck), checkpoint_dir, containers, .. } => each(&containers, |c| {
            ops::start_from_checkpoint(c, &ck, checkpoint_dir.as_deref())?;
            println!("{}", c.name);
            Ok(())
        }),
        Cmd::Start { attach, interactive, containers, .. } => cmd_start(containers, attach, interactive),
        Cmd::Stop { time, signal, containers } => each(&containers, |c| {
            ops::stop(c, time, signal.as_deref())?;
            println!("{}", containers.iter().find(|n| c.id.starts_with(n.as_str()) || &c.name == *n).cloned().unwrap_or_else(|| c.name.clone()));
            Ok(())
        }),
        Cmd::Restart { time, signal, containers } => each(&containers, |c| {
            ops::restart(c, time, signal.as_deref())?;
            println!("{}", containers.iter().find(|n| c.id.starts_with(n.as_str()) || &c.name == *n).cloned().unwrap_or_else(|| c.name.clone()));
            Ok(())
        }),
        Cmd::Kill { signal, containers } => each(&containers, |c| {
            ops::kill(c, &signal)?;
            println!("{}", containers.iter().find(|n| c.id.starts_with(n.as_str()) || &c.name == *n).cloned().unwrap_or_else(|| c.name.clone()));
            Ok(())
        }),
        Cmd::Rm { force, volumes, containers, .. } => each(&containers, |c| {
            ops::remove(c, force, volumes)?;
            println!("{}", containers.iter().find(|n| c.id.starts_with(n.as_str()) || &c.name == *n).cloned().unwrap_or_else(|| c.name.clone()));
            Ok(())
        }),
        Cmd::Ps { all, quiet, no_trunc, latest, last, size, filter, format } => cmd_ps(all, quiet, no_trunc, latest, last, size, filter, format),
        Cmd::Logs { follow, tail, timestamps, details, since, until, container } => cmd_logs(&container, follow, tail, timestamps, details, since, until),
        Cmd::Exec { detach, interactive, tty, env, env_file, user, workdir, privileged, container, cmd, .. } => {
            let c = container::find(&container)?;
            let env = remote::client_env(&env, &env_file)?;
            let opts = ExecOpts { cmd, tty, interactive, detach, env, user, workdir, privileged, console_size: format::console_size() };
            match exec::run_cli(&c, &opts) {
                Ok(code) => Ok(code),
                Err(err) => {
                    eprintln!("{}", runtime::error_message(&err));
                    Ok(runtime::exit_code_of(&err))
                }
            }
        }
        Cmd::Inspect { format, kind, names, size } => cmd_inspect(names, format, kind, size),
        Cmd::Search { limit, filter, no_trunc, format: fmt, term } => {
            let filters = filters::Filters::from_cli(&filter)?;
            show_search(crate::registry::search_filtered(&term, limit, &filters)?.iter(), no_trunc, fmt)
        }
        Cmd::Pull { quiet, platform, image: name, .. } => {
            let mut out = std::io::stdout();
            let r = crate::reference::Reference::parse(&name)?;
            if !quiet && !name.contains(':') && !name.contains('@') {
                println!("Using default tag: latest");
            }
            let mut po = PullOutput { out: &mut out, quiet };
            image::pull(&name, platform.as_deref(), &mut po)?;
            if quiet {
                println!("{}", r.full_string());
            }
            Ok(0)
        }
        Cmd::Push { image: name, quiet } => crate::transfer::push(&name, quiet).map(|_| 0),
        Cmd::Images { all, quiet, no_trunc, digests, filter, format, repository } => cmd_images(quiet, no_trunc, digests, filter, format, repository, all),
        Cmd::Rmi { images, force, .. } => cmd_rmi(images, force),
        Cmd::Tag { source, target } => {
            let id = image::resolve(&source)?.ok_or_else(|| anyhow!("No such image: {}", source))?;
            image::tag(&id, &target)?;
            image::copy_descriptors(&source, &target)?;
            Ok(0)
        }
        Cmd::Version { format } => cmd_version(format),
        Cmd::Info { format } => cmd_info(format),
        Cmd::Wait { containers } => each(&containers, |c| {
            println!("{}", ops::wait_exit(c)?);
            Ok(())
        }),
        Cmd::Update { memory, memory_swap, memory_reservation, cpus, cpu_shares, cpu_quota, cpu_period, cpuset_cpus, pids_limit, restart, containers } => {
            let u = ops::Update {
                memory: memory.as_deref().map(util::parse_bytes).transpose()?,
                memory_swap: match memory_swap.as_deref() {
                    Some("-1") => Some(-1),
                    Some(v) => Some(util::parse_bytes(v)?),
                    None => None,
                },
                memory_reservation: memory_reservation.as_deref().map(util::parse_bytes).transpose()?,
                nano_cpus: cpus.map(|c| (c * 1e9) as i64),
                cpu_shares,
                cpu_quota,
                cpu_period,
                cpuset_cpus,
                pids_limit,
                restart,
            };
            each(&containers, |c| {
                ops::update(c, &u)?;
                println!("{}", containers.iter().find(|n| c.id.starts_with(n.as_str()) || &c.name == *n).cloned().unwrap_or_else(|| c.name.clone()));
                Ok(())
            })
        }
        Cmd::Pause { containers } => each(&containers, |c| {
            ops::pause(c, true)?;
            println!("{}", c.name);
            Ok(())
        }),
        Cmd::Unpause { containers } => each(&containers, |c| {
            ops::pause(c, false)?;
            println!("{}", c.name);
            Ok(())
        }),
        Cmd::Rename { container: name, new_name } => {
            let c = container::find(&name)?;
            ops::rename(&c, &new_name)?;
            Ok(0)
        }
        Cmd::Port { container: name, port } => {
            let c = container::find(&name)?;
            for p in &c.spec.ports {
                let key = format!("{}/{}", p.container_port, p.proto);
                if let Some(want) = &port {
                    let want = if want.contains('/') { want.clone() } else { format!("{}/tcp", want) };
                    if want != key {
                        continue;
                    }
                    for ip in p.host_ips() {
                        println!("{}:{}", crate::container::bracket_ip(ip), p.host_port);
                    }
                } else {
                    for ip in p.host_ips() {
                        println!("{} -> {}:{}", key, crate::container::bracket_ip(ip), p.host_port);
                    }
                }
            }
            Ok(0)
        }
        Cmd::Top { container: name, .. } => cmd_top(&name),
        Cmd::Stats { all, no_stream, no_trunc, format, containers } => cmd_stats(all, no_stream, no_trunc, format, containers),
        Cmd::Attach { no_stdin, container: name, .. } => cmd_attach(&name, no_stdin),
        Cmd::Cp { src, dst, follow, .. } => crate::transfer::cp_with(&src, &dst, follow).map(|_| 0),
        Cmd::Diff { container: name } => crate::transfer::diff(&name).map(|_| 0),
        Cmd::Commit { author, message, change, pause, container: name, repository } => {
            let id = crate::transfer::commit(&name, repository.as_deref(), author, message, &change, pause)?;
            println!("{}", id);
            Ok(0)
        }
        Cmd::Save { output, images } => crate::transfer::save(&images, output.as_deref()).map(|_| 0),
        Cmd::Load { input, quiet } => crate::transfer::load(input.as_deref(), quiet).map(|_| 0),
        Cmd::Export { output, container: name } => crate::transfer::export(&name, output.as_deref()).map(|_| 0),
        Cmd::Import { file, repository, change, message } => {
            let id = crate::transfer::import(&file, repository.as_deref(), &change, message)?;
            println!("{}", id);
            Ok(0)
        }
        Cmd::History { no_trunc, quiet, format, image: name, .. } => crate::transfer::history(&name, no_trunc, quiet, format).map(|_| 0),
        Cmd::Build { tag, file, build_arg, no_cache, quiet, target, label, platform, pull, context, secret, ssh, build_context, add_host, call, check, .. } => {
            let call = if check { Some("check".to_string()) } else { call.filter(|c| c != "build") };
            if let Some(call) = call {
                return crate::frontend::cli_call(&call, &context, file.as_deref(), target.as_deref(), &build_arg);
            }
            let named_contexts = build_context.iter().map(|c| crate::build::parse_named_context(c)).collect::<Result<Vec<_>>>()?;
            let opts = crate::build::BuildOpts { tags: tag, attest_names: vec![], provenance: Some("min".into()), sbom: None, dockerfile: file, build_args: build_arg, no_cache, quiet, target, labels: label, platform, pull, context, secrets: secret, ssh, session: None, named_contexts, extra_hosts: add_host };
            let id = crate::build::build(&opts)?;
            if quiet {
                println!("{}", crate::image::load(&id)?.display_id());
            }
            Ok(0)
        }
        Cmd::Login { username, password, password_stdin, server } => crate::transfer::login(server, username, password, password_stdin).map(|_| 0),
        Cmd::Logout { server } => crate::transfer::logout(server).map(|_| 0),
        Cmd::Events { since, until, filter, format } => {
            let since = since.as_deref().and_then(crate::events::parse_time);
            let until = until.as_deref().and_then(crate::events::parse_time);
            let f = crate::events::Filter::new(filters::Filters::from_cli(&filter)?)?;
            let print = event_printer(format.as_deref())?;
            crate::events::read(since, until, until.is_none() || until.map(|u| u > util::now_nanos()).unwrap_or(false), &f, print);
            Ok(0)
        }
        Cmd::Checkpoint(ck) => match ck {
            CheckpointCmd::Create { leave_running, checkpoint_dir, container: name, checkpoint } => {
                let c = container::find(&name)?;
                crate::checkpoint::create(&c, &checkpoint, checkpoint_dir.as_deref(), leave_running)?;
                println!("{}", checkpoint);
                Ok(0)
            }
            CheckpointCmd::Ls { checkpoint_dir, container: name } => {
                let c = container::find(&name)?;
                let mut rows = vec![vec!["CHECKPOINT NAME".to_string()]];
                for m in crate::checkpoint::list(&c, checkpoint_dir.as_deref()) {
                    rows.push(vec![m.name]);
                }
                print!("{}", format::tabwrite(&rows));
                Ok(0)
            }
            CheckpointCmd::Rm { checkpoint_dir, container: name, checkpoint } => {
                let c = container::find(&name)?;
                crate::checkpoint::remove(&c, &checkpoint, checkpoint_dir.as_deref())?;
                Ok(0)
            }
        },
        Cmd::Plugin(p) => cmd_plugin(p),
        Cmd::Swarm(c) => crate::swarm_cli::cmd_swarm(c),
        Cmd::Node(c) => crate::swarm_cli::cmd_node(c),
        Cmd::Service(c) => crate::swarm_cli::cmd_service(c),
        Cmd::Secret(c) => crate::swarm_cli::cmd_secret("secrets", c),
        Cmd::Config(c) => crate::swarm_cli::cmd_secret("configs", c),
        Cmd::Stack(c) => crate::stack::cmd_stack(c),
        Cmd::Compose(a) => Ok(crate::compose::main(a)),
        Cmd::Network(n) => cmd_network(n),
        Cmd::Volume(v) => cmd_volume(v),
        Cmd::System(s) => cmd_system(s),
        Cmd::Builder(b) => cmd_builder(b),
        Cmd::ContainerPrune { filter, .. } => {
            let (c, freed) = ops::prune_containers(&prune_filter(&filter)?)?;
            if !c.is_empty() {
                println!("Deleted Containers:\n{}\n", c.join("\n"));
            }
            println!("Total reclaimed space: {}", util::human_size(freed));
            Ok(0)
        }
        Cmd::ImagePrune { all, filter, .. } => {
            let (i, freed) = ops::prune_images(all, &prune_filter(&filter)?)?;
            let i = image_prune_lines(&i);
            if !i.is_empty() {
                println!("Deleted Images:\n{}\n", i.join("\n"));
            }
            println!("Total reclaimed space: {}", util::human_size(freed));
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_prune_refuses_until_with_volumes() {
        let f = |a: &str| filters::Filters::from_cli(&[a.to_string()]).unwrap();
        assert!(check_system_prune(true, &f("until=24h")).is_err());
        assert!(check_system_prune(false, &f("until=24h")).is_ok());
        assert!(check_system_prune(true, &f("label=a")).is_ok());
    }

    #[test]
    fn help_and_host_flags_coexist() {
        let parse = |args: &str| parse_cli(&args.split_whitespace().map(String::from).collect::<Vec<_>>());
        for args in ["history --help", "service update --help", "service create --help"] {
            assert_eq!(parse(&format!("fast-docker {args}")).err().unwrap().kind(), clap::error::ErrorKind::DisplayHelp);
        }
        for args in ["-H local ps", "ps -H local", "ps --host local", "history -H false demo", "history --host local demo"] {
            assert!(parse(&format!("fast-docker {args}")).is_ok(), "{args}");
        }
    }

    #[test]
    fn parse_run_flags() {
        let cli = Cli::try_parse_from(["fast-docker", "run", "-it", "--rm", "-e", "A=1", "-p", "8080:80", "-h", "box", "alpine", "sh", "-c", "echo -n hi"]).unwrap();
        match cli.cmd {
            Cmd::Run(a) => {
                assert!(a.interactive && a.tty && a.rm);
                assert_eq!(a.hostname.as_deref(), Some("box"));
                assert_eq!(a.args, vec!["alpine", "sh", "-c", "echo -n hi"]);
            }
            _ => panic!("not run"),
        }
    }

    #[test]
    fn capabilities_are_normalized_like_the_docker_cli() {
        let v = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(effective_caps(&v(&["net_admin", "CAP_SYS_TIME"]), &v(&["chown"])), (v(&["CAP_NET_ADMIN", "CAP_SYS_TIME"]), v(&["CAP_CHOWN"])));
        assert_eq!(effective_caps(&v(&["all", "kill"]), &v(&[])), (v(&["ALL", "CAP_KILL"]), v(&[])));
        assert_eq!(effective_caps(&v(&["chown"]), &v(&["CHOWN", "kill"])), (v(&["CAP_CHOWN"]), v(&["CAP_CHOWN", "CAP_KILL"])));
        assert_eq!(effective_caps(&v(&["cap_kill", "KILL"]), &v(&[])), (v(&["CAP_KILL"]), v(&[])));
    }

    #[test]
    fn device_options() {
        assert_eq!(parse_weight_device("/dev/sda:200").unwrap(), json!({"Path": "/dev/sda", "Weight": 200}));
        assert_eq!(parse_weight_device("/dev/sda:5").unwrap_err().to_string(), "invalid weight for device: /dev/sda:5");
        assert_eq!(parse_weight_device("sda:200").unwrap_err().to_string(), "bad format for device path: sda:200");
        assert_eq!(parse_throttle_device("/dev/sda:1mb", true).unwrap(), json!({"Path": "/dev/sda", "Rate": 1048576}));
        assert_eq!(parse_throttle_device("/dev/sda:1000", false).unwrap(), json!({"Path": "/dev/sda", "Rate": 1000}));
        assert!(parse_throttle_device("/dev/sda:1mb", false).is_err());
        assert_eq!(validate_device_cgroup_rule("c 1:3 rwm").unwrap(), "c 1:3 rwm");
        assert_eq!(validate_device_cgroup_rule("a *:* m").unwrap(), "a *:* m");
        assert_eq!(validate_device_cgroup_rule("x 1:3 r").unwrap_err().to_string(), "invalid device cgroup format 'x 1:3 r'");
    }

    #[test]
    fn run_flags_only_the_api_used_to_accept() {
        let cli = Cli::try_parse_from(["fast-docker", "create", "--cpuset-mems", "0", "--blkio-weight", "300", "--annotation", "a=b", "--link-local-ip", "169.254.1.1", "--oom-kill-disable", "--cap-add", "net_admin", "alpine"]).unwrap();
        let Cmd::Create(a) = cli.cmd else { panic!("not create") };
        let o = create_opts(&a).unwrap();
        assert_eq!(o.spec.cpuset_mems, "0");
        assert_eq!(o.spec.blkio_weight, 300);
        assert_eq!(o.spec.annotations.get("a").map(String::as_str), Some("b"));
        assert_eq!(o.spec.link_local_ips, ["169.254.1.1"]);
        assert_eq!(o.spec.cap_add, ["CAP_NET_ADMIN"]);
        assert_eq!(o.oom_kill_disable, Some(true));
        assert_eq!(ops::create_warnings(&o), ["Your kernel does not support OomKillDisable. OomKillDisable discarded."]);
    }

    #[test]
    fn management_rewrite() {
        let a = rewrite_args(vec!["fast-docker".into(), "container".into(), "ls".into(), "-a".into()]);
        assert_eq!(a, vec!["fast-docker", "ps", "-a"]);
        let a = rewrite_args(vec!["fast-docker".into(), "image".into(), "inspect".into(), "x".into()]);
        assert_eq!(a, vec!["fast-docker", "inspect", "--type=image", "x"]);
    }

    #[test]
    fn df_summary_matches_docker_rules() {
        let df = json!({
            "LayersSize": 1000,
            "Images": [
                {"Size": 600, "SharedSize": 400, "Containers": 1},
                {"Size": 500, "SharedSize": 400, "Containers": 0},
                {"Size": 300, "SharedSize": 0, "Containers": 0},
            ],
            "Containers": [{"State": "running", "SizeRw": 100}, {"State": "paused", "SizeRw": 50}, {"State": "exited", "SizeRw": 50}],
            "Volumes": [{"UsageData": {"Size": 10, "RefCount": 1}}, {"UsageData": {"Size": 30, "RefCount": 0}}, {"UsageData": {"Size": -1, "RefCount": 0}}],
            "BuildCache": [{"Size": 2000, "InUse": false, "Shared": false}, {"Size": 500, "InUse": true, "Shared": false}, {"Size": 70, "Shared": true}],
        });
        let rows = df_summary(&df);
        let cells: Vec<Vec<String>> = rows.iter().map(|r| ["Type", "TotalCount", "Active", "Size", "Reclaimable"].iter().map(|k| r[k].as_str().unwrap().to_string()).collect()).collect();
        assert_eq!(cells[0], ["Images", "3", "1", "1kB", "400B (40%)"]);
        assert_eq!(cells[1], ["Containers", "3", "2", "200B", "50B (25%)"]);
        assert_eq!(cells[2], ["Local Volumes", "3", "1", "40B", "30B (75%)"]);
        assert_eq!(cells[3], ["Build Cache", "3", "1", "2.5kB", "2kB"]);
        let empty = df_summary(&json!({}));
        assert_eq!(empty[1]["Reclaimable"], "0B");
        assert_eq!(empty[3]["TotalCount"], "0");
    }
}

#[cfg(test)]
#[path = "bug_pbt/cli_g3.rs"]
mod bug_pbt_g3;

#[cfg(test)]
#[path = "bug_pbt/cli_g1.rs"]
pub(crate) mod bug_pbt_g1;

#[cfg(test)]
#[path = "bug_pbt/cli.rs"]
mod bug_pbt;

#[cfg(test)]
#[path = "bug_pbt/cli_g6b.rs"]
mod bug_pbt_g6b;

#[cfg(test)]
#[path = "bug_pbt/cli_g2.rs"]
mod bug_pbt_g2;

#[cfg(test)]
#[path = "bug_pbt/cli_g8.rs"]
mod bug_pbt_g8;

#[cfg(test)]
#[path = "bug_pbt/cli_g9.rs"]
mod bug_pbt_g9;
