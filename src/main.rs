#![recursion_limit = "512"]
#[cfg(target_os = "linux")]
mod api;
#[cfg(target_os = "linux")]
mod build;
#[cfg(target_os = "linux")]
mod buildkit;
#[cfg(target_os = "linux")]
mod sbom;
#[cfg(target_os = "linux")]
mod cgroup;
#[cfg(target_os = "linux")]
mod checkpoint;
#[cfg(target_os = "linux")]
mod cli;
#[cfg(target_os = "linux")]
mod compose;
#[cfg(target_os = "linux")]
mod compose_load;
#[cfg(target_os = "linux")]
mod compose_model;
#[cfg(target_os = "linux")]
mod compose_schema;
#[cfg(target_os = "linux")]
mod compose_yaml;
#[cfg(target_os = "linux")]
mod container;
#[cfg(target_os = "linux")]
mod copyplan;
#[cfg(target_os = "linux")]
mod dns;
#[cfg(target_os = "linux")]
mod events;
#[cfg(target_os = "linux")]
mod exec;
#[cfg(target_os = "linux")]
mod engine;
#[cfg(target_os = "linux")]
mod engine_swarm;
#[cfg(target_os = "linux")]
mod errdefs;
#[cfg(target_os = "linux")]
mod filters;
#[cfg(target_os = "linux")]
mod format;
#[cfg(target_os = "linux")]
mod frontend;
#[cfg(target_os = "linux")]
mod h2;
#[cfg(target_os = "linux")]
mod health;
#[cfg(target_os = "linux")]
mod hpack;
#[cfg(target_os = "linux")]
mod hpack_tables;
#[cfg(target_os = "linux")]
mod image;
#[cfg(target_os = "linux")]
mod init;
#[cfg(target_os = "linux")]
mod inspect;
#[cfg(target_os = "linux")]
mod layer;
#[cfg(target_os = "linux")]
mod logdrivers;
#[cfg(target_os = "linux")]
mod logs;
#[cfg(target_os = "linux")]
mod managed;
#[cfg(target_os = "linux")]
mod mounts;
#[cfg(target_os = "linux")]
mod netlink;
#[cfg(target_os = "linux")]
mod ipam;
#[cfg(target_os = "linux")]
mod network;
#[cfg(target_os = "linux")]
mod ops;
#[cfg(target_os = "linux")]
mod plugins;
#[cfg(target_os = "linux")]
mod proto;
#[cfg(target_os = "linux")]
mod reference;
#[cfg(target_os = "linux")]
mod registry;
#[cfg(target_os = "linux")]
mod remote;
#[cfg(target_os = "linux")]
mod rootless;
#[cfg(target_os = "linux")]
mod runtime;
#[cfg(target_os = "linux")]
mod security;
#[cfg(target_os = "linux")]
mod shim;
#[cfg(target_os = "linux")]
mod stack;
#[cfg(target_os = "linux")]
mod swarm;
#[cfg(target_os = "linux")]
mod swarm_ca;
#[cfg(target_os = "linux")]
mod swarm_cli;
#[cfg(target_os = "linux")]
mod swarm_rpc;
#[cfg(target_os = "linux")]
mod term;
#[cfg(target_os = "linux")]
mod transfer;
#[cfg(target_os = "linux")]
mod util;
#[cfg(target_os = "linux")]
mod watch;

#[cfg(target_os = "macos")]
mod machine;
#[cfg(any(target_os = "macos", test))]
mod machine_args;
#[cfg(target_os = "macos")]
mod menubar;
#[cfg(any(target_os = "macos", test))]
mod vmmemory;
#[cfg(target_os = "linux")]
mod vmguest;
mod context;
mod dns_forward;
#[cfg(target_os = "linux")]
mod dns_wire;
mod template;
mod tty;
mod polled;
mod vmflow;
mod vmproto;

#[cfg(target_os = "macos")]
fn main() {
    std::process::exit(machine::main());
}

#[cfg(target_os = "linux")]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.first().map(|a| a == "/init").unwrap_or(false) {
        std::process::exit(vmguest::init_main());
    }
    if args.get(1).map(|a| a == "__vmagent").unwrap_or(false) {
        std::process::exit(vmguest::agent_main());
    }
    if args.get(1).map(|a| a == "__shim").unwrap_or(false) {
        std::process::exit(shim::shim_main(&args[2..]));
    }
    if args.get(1).map(|a| a == "__pause").unwrap_or(false) {
        std::process::exit(rootless::pause_main());
    }
    if let Err(e) = rootless::enter() {
        eprintln!("Error: {:#}", e);
        std::process::exit(1);
    }
    if args.get(1).map(|a| a == "__swarmd").unwrap_or(false) {
        std::process::exit(swarm::daemon_main());
    }
    std::process::exit(cli::main());
}
