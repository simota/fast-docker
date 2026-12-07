#![recursion_limit = "512"]
mod api;
mod build;
mod buildkit;
mod cgroup;
mod checkpoint;
mod cli;
mod container;
mod dns;
mod events;
mod exec;
mod format;
mod frontend;
mod h2;
mod health;
mod hpack;
mod hpack_tables;
mod image;
mod init;
mod inspect;
mod logs;
mod managed;
mod mounts;
mod netlink;
mod network;
mod ops;
mod plugins;
mod proto;
mod reference;
mod registry;
mod rootless;
mod runtime;
mod security;
mod shim;
mod stack;
mod swarm;
mod swarm_ca;
mod swarm_cli;
mod swarm_rpc;
mod term;
mod transfer;
mod util;

fn main() {
    let argv0 = std::env::args().next().unwrap_or_default();
    if argv0.ends_with("docker-init") {
        std::process::exit(init::main());
    }
    let args: Vec<String> = std::env::args().collect();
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
