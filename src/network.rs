use crate::container::{self, Container, EndpointState, NetAttach, PortBinding};
use crate::ipam::Block;
use crate::netlink::{if_index, Netlink};
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::json;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

pub const DEFAULT_NETWORK: &str = "bridge";
const HOST_GATEWAY: &str = "host-gateway";
const MTU: u32 = 1500;
const OVERLAY_MTU: u32 = 1450;
pub const BRIDGE_NAME_OPTION: &str = "com.docker.network.bridge.name";
pub const ICC_OPTION: &str = "com.docker.network.bridge.enable_icc";
pub const MASQUERADE_OPTION: &str = "com.docker.network.bridge.enable_ip_masquerade";
pub const VXLAN_OPTION: &str = "com.docker.network.driver.overlay.vxlanid_list";

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Network {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub bridge: String,
    pub subnet: String,
    pub gateway: String,
    pub created: i128,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub internal: bool,
    #[serde(default)]
    pub ipv6: bool,
    #[serde(default)]
    pub subnet6: String,
    #[serde(default)]
    pub gateway6: String,
    #[serde(default)]
    pub options: BTreeMap<String, String>,
    #[serde(default)]
    pub ipam_driver: String,
    #[serde(default)]
    pub ipam_pool: String,
    #[serde(default)]
    pub subnet_auto: bool,
    #[serde(default)]
    pub subnet6_auto: bool,
    #[serde(default)]
    pub attachable: bool,
    #[serde(default)]
    pub ingress: bool,
}

impl Network {
    pub fn prefix(&self) -> (Ipv4Addr, u8) {
        let (ip, len) = self.subnet.split_once('/').unwrap_or((&self.subnet, "16"));
        (ip.parse().unwrap_or(Ipv4Addr::new(10, 88, 0, 0)), len.parse().unwrap_or(16))
    }
    pub fn gateway_ip(&self) -> Ipv4Addr {
        self.gateway.parse().unwrap_or(Ipv4Addr::new(10, 88, 0, 1))
    }
    pub fn prefix6(&self) -> Option<(Ipv6Addr, u8)> {
        if !self.ipv6 {
            return None;
        }
        let (ip, len) = self.subnet6.split_once('/')?;
        Some((ip.parse().ok()?, len.parse().ok()?))
    }
    pub fn gateway6_ip(&self) -> Option<Ipv6Addr> {
        self.gateway6.parse().ok()
    }
    pub fn is_user_defined(&self) -> bool {
        self.name != DEFAULT_NETWORK
    }
    pub fn is_remote(&self) -> bool {
        !matches!(self.driver.as_str(), "bridge" | "host" | "null" | "overlay" | "")
    }
    pub fn mtu(&self) -> u32 {
        if self.driver == "overlay" {
            OVERLAY_MTU
        } else {
            MTU
        }
    }
    pub fn vni(&self) -> Option<u32> {
        self.options.get(VXLAN_OPTION).and_then(|v| v.split(',').next()).and_then(|v| v.trim().parse().ok())
    }
    pub fn vxlan_name(&self) -> String {
        format!("vx-{}", &self.id[..self.id.len().min(11)])
    }
    pub fn scope(&self) -> &'static str {
        if self.driver == "overlay" {
            "swarm"
        } else {
            "local"
        }
    }
    pub fn uses_ipam_plugin(&self) -> bool {
        !self.ipam_driver.is_empty() && self.ipam_driver != "default"
    }
}

pub fn endpoint_id(cid: &str, n: &Network) -> String {
    util::random_id_stable(cid, &n.id)
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CreateNet {
    pub subnets: Vec<String>,
    pub gateways: Vec<String>,
    pub internal: bool,
    pub ipv6: bool,
    pub labels: BTreeMap<String, String>,
    pub driver: String,
    pub options: BTreeMap<String, String>,
    pub ipam_driver: String,
    pub attachable: bool,
    pub ingress: bool,
}

fn net_root() -> PathBuf {
    util::root().join("networks")
}

fn net_lock() -> Result<util::FileLock> {
    util::lock_file(&net_root().join(".lock"))
}

fn builtin_id(name: &str) -> String {
    util::random_id_stable(name, &util::root().to_string_lossy())
}

fn builtin(name: &str) -> Option<Network> {
    match name {
        "host" | "none" => Some(Network {
            id: builtin_id(name),
            name: name.into(),
            driver: if name == "host" { "host" } else { "null" }.into(),
            ..Default::default()
        }),
        _ => None,
    }
}

const DEFAULT_BRIDGE: &str = "fast-docker0";

fn route_subnets(routes: &str, skip_iface: &str) -> Vec<String> {
    routes
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let (iface, dest, mask) = (*f.first()?, u32::from_str_radix(f.get(1)?, 16).ok()?, u32::from_str_radix(f.get(7)?, 16).ok()?);
            (iface != skip_iface && mask != 0).then(|| format!("{}/{}", Ipv4Addr::from(u32::from_be(dest)), u32::from_be(mask).count_ones()))
        })
        .collect()
}

fn host_route_subnets(skip_iface: &str) -> Vec<String> {
    route_subnets(&fs::read_to_string("/proc/net/route").unwrap_or_default(), skip_iface)
}

fn free_bridge_subnet(used: &[String]) -> Option<String> {
    (88..=254).map(|i| format!("10.{}.0.0/16", i)).find(|s| !used.iter().any(|u| subnets_overlap(u, s)))
}

/// The default bridge's subnet for a host whose `/proc/net/route` reads `routes`.
fn pick_default_bridge_subnet(routes: &str) -> String {
    free_bridge_subnet(&route_subnets(routes, DEFAULT_BRIDGE)).unwrap_or_else(|| "10.88.0.0/16".into())
}

/// The subnet `network create` picks when none is given: overlay networks take a
/// /24 outside the existing networks, bridge networks a /16 outside the existing
/// networks and the host's routes.
fn auto_subnet(driver: &str, used: &[String], routes: &[String]) -> Option<String> {
    if driver == "overlay" {
        return (0..=255).map(|i| format!("10.0.{}.0/24", i)).find(|s| !used.iter().any(|u| subnets_overlap(u, s)));
    }
    let used_or_routed: Vec<String> = used.iter().chain(routes).cloned().collect();
    free_bridge_subnet(&used_or_routed)
}

fn default_bridge_subnet() -> (String, String) {
    if let Ok(subnet) = std::env::var("FAST_DOCKER_BRIDGE_SUBNET") {
        let gateway = std::env::var("FAST_DOCKER_BRIDGE_GATEWAY").unwrap_or_else(|_| "10.88.0.1".into());
        return (subnet, gateway);
    }
    let saved = net_root().join("default-bridge-subnet");
    let subnet = match fs::read_to_string(&saved) {
        Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => {
            let s = pick_default_bridge_subnet(&fs::read_to_string("/proc/net/route").unwrap_or_default());
            if fs::create_dir_all(net_root()).is_ok() {
                let _ = util::write_atomic(&saved, s.as_bytes());
            }
            s
        }
    };
    let base: Ipv4Addr = subnet.split('/').next().and_then(|b| b.parse().ok()).unwrap_or(Ipv4Addr::new(10, 88, 0, 0));
    (subnet, Ipv4Addr::from(u32::from(base) + 1).to_string())
}

fn default_bridge() -> Network {
    let (subnet, gateway) = default_bridge_subnet();
    Network {
        id: builtin_id(DEFAULT_NETWORK),
        name: DEFAULT_NETWORK.into(),
        driver: "bridge".into(),
        bridge: DEFAULT_BRIDGE.into(),
        subnet,
        gateway,
        created: 0,
        ..Default::default()
    }
}

pub fn list() -> Result<Vec<Network>> {
    let mut out = vec![default_bridge(), builtin("host").unwrap(), builtin("none").unwrap()];
    if let Ok(rd) = fs::read_dir(net_root()) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map(|x| x == "json").unwrap_or(false)
                && !p.to_string_lossy().ends_with(".leases.json")
            {
                if let Ok(n) = util::read_json::<Network>(&p) {
                    out.push(n);
                }
            }
        }
    }
    Ok(out)
}

pub fn find(name: &str) -> Result<Network> {
    let all = list()?;
    if let Some(n) = all.iter().find(|n| n.name == name || n.id == name) {
        return Ok(n.clone());
    }
    let m: Vec<_> = all.iter().filter(|n| n.id.starts_with(name)).collect();
    if m.len() == 1 {
        return Ok(m[0].clone());
    }
    bail!("network {} not found", name)
}

pub fn create(name: &str, opts: CreateNet) -> Result<Network> {
    if opts.driver == "overlay" && crate::swarm::is_manager() {
        if let Some(v) = crate::swarm::forward("network_create", json!([name, opts]))? {
            return Ok(serde_json::from_value(v)?);
        }
        let n = create_local(name, opts)?;
        crate::swarm::networks_changed()?;
        crate::swarm::commit()?;
        return Ok(n);
    }
    let n = create_local(name, opts)?;
    if n.driver == "bridge" {
        if let Err(e) = ensure_bridge(&n) {
            let _ = remove(&n.name);
            return Err(e);
        }
    }
    Ok(n)
}

fn subnets_overlap(a: &str, b: &str) -> bool {
    matches!((Block::parse(a), Block::parse(b)), (Some(a), Some(b)) if a.overlaps(&b))
}

fn validate_subnet(subnet: &str, gateway: Option<&str>) -> Result<()> {
    let invalid = |what: String| crate::errdefs::invalid_parameter(format!("invalid network config:\n{}", what));
    let block = Block::parse(subnet).ok_or_else(|| invalid(format!("invalid subnet {}: invalid CIDR block notation", subnet)))?;
    let (ip, len) = subnet.split_once('/').unwrap_or_default();
    if ip.parse() != Ok(block.address(0)) {
        return Err(invalid(format!("invalid subnet {}: it should be {}/{}", subnet, block.address(0), len)));
    }
    let Some(gateway) = gateway.filter(|g| !g.is_empty()) else { return Ok(()) };
    let ip: IpAddr = gateway.parse().map_err(|_| invalid(format!("invalid gateway {}: invalid address", gateway)))?;
    if !block.contains(ip) {
        return Err(invalid(format!("invalid gateway {}: parent subnet {} doesn't contain this address", gateway, subnet)));
    }
    if !block.is_host(ip) {
        bail!("failed to allocate gateway ({}): Address already in use", gateway);
    }
    Ok(())
}

fn default_gateway(subnet: &str) -> Result<String> {
    let block = Block::parse(subnet).ok_or_else(|| anyhow!("invalid subnet {}", subnet))?;
    Ok(block.lowest_host().ok_or_else(|| anyhow!("no available addresses in {}", subnet))?.to_string())
}

fn create_local(name: &str, opts: CreateNet) -> Result<Network> {
    let _l = net_lock()?;
    let all = list()?;
    if all.iter().any(|n| n.name == name) {
        bail!("network with name {} already exists", name);
    }
    let pick = |v6: bool| -> Option<(String, Option<String>)> {
        opts.subnets.iter().enumerate().find(|(_, s)| s.contains(':') == v6).map(|(i, s)| {
            let gw = opts.gateways.iter().find(|g| g.contains(':') == v6).cloned().or_else(|| opts.gateways.get(i).cloned().filter(|g| g.contains(':') == v6));
            (s.clone(), gw)
        })
    };
    let driver = if opts.driver.is_empty() { "bridge".to_string() } else { opts.driver.clone() };
    if driver == "overlay" && !crate::swarm::is_manager() {
        bail!("This node is not a swarm manager. Use \"docker swarm init\" or \"docker swarm join\" to connect this node to swarm and try again.");
    }
    if driver != "bridge" && driver != "overlay" {
        let plugin = crate::plugins::get(&driver, "NetworkDriver").map_err(|e| if e.to_string().contains("not found") { anyhow!("plugin \"{}\" not found", driver) } else { e })?;
        let caps = plugin.call("NetworkDriver.GetCapabilities", &json!({}))?;
        if caps["Scope"].as_str().unwrap_or("local") == "global" {
            bail!("network driver {} has global scope, which requires swarm mode", driver);
        }
    }
    let mut ipam_pool = String::new();
    let ipam_pick = if !opts.ipam_driver.is_empty() && opts.ipam_driver != "default" {
        let ipam = crate::plugins::get(&opts.ipam_driver, "IpamDriver")?;
        let spaces = ipam.call("IpamDriver.GetDefaultAddressSpaces", &json!({}))?;
        let space = spaces["LocalDefaultAddressSpace"].as_str().unwrap_or("local").to_string();
        let want = pick(false).map(|(s, _)| s).unwrap_or_default();
        let pool = ipam.call("IpamDriver.RequestPool", &json!({"AddressSpace": space, "Pool": want, "SubPool": "", "Options": {}, "V6": false}))?;
        ipam_pool = pool["PoolID"].as_str().unwrap_or_default().to_string();
        let subnet = pool["Pool"].as_str().ok_or_else(|| anyhow!("{}: RequestPool returned no pool", opts.ipam_driver))?.to_string();
        let want_gw = pick(false).and_then(|(_, g)| g).unwrap_or_default();
        let gw = ipam.call("IpamDriver.RequestAddress", &json!({"PoolID": ipam_pool, "Address": want_gw, "Options": {"RequestAddressType": "com.docker.network.gateway"}}))?;
        let gw = gw["Address"].as_str().unwrap_or_default().split('/').next().unwrap_or_default().to_string();
        Some((subnet, Some(gw)))
    } else {
        None
    };
    let used: Vec<String> = all.iter().filter(|n| !n.subnet.is_empty()).map(|n| n.subnet.clone()).collect();
    let routes = host_route_subnets(DEFAULT_BRIDGE);
    let uses_plugin = ipam_pick.is_some();
    let subnet_auto = !uses_plugin && pick(false).is_none();
    let (subnet, gw4) = match ipam_pick.or_else(|| pick(false)) {
        Some(x) => {
            if !uses_plugin {
                validate_subnet(&x.0, x.1.as_deref())?;
            }
            if driver == "bridge" && used.iter().any(|u| subnets_overlap(u, &x.0)) {
                bail!("invalid pool request: Pool overlaps with other one on this address space");
            }
            x
        }
        None => {
            let s = auto_subnet(&driver, &used, &routes).ok_or_else(|| anyhow!("no free subnet"))?;
            (s, None)
        }
    };
    let gateway = gw4.map_or_else(|| default_gateway(&subnet), Ok)?;
    let id = if driver == "overlay" { crate::swarm::new_id() } else { util::random_id() };
    let mut options = opts.options.clone();
    if driver == "overlay" && !options.contains_key(VXLAN_OPTION) {
        let used: Vec<u32> = all.iter().filter_map(|n| n.vni()).collect();
        let vni = if opts.ingress { 4096 } else { (4097..).find(|v| !used.contains(v)).unwrap_or(4097) };
        options.insert(VXLAN_OPTION.into(), vni.to_string());
    }
    let explicit6 = pick(true);
    if let Some((s6, g6)) = &explicit6 {
        validate_subnet(s6, g6.as_deref())?;
    }
    if let Some((s6, _)) = explicit6.as_ref().filter(|_| driver == "bridge") {
        if all.iter().any(|n| subnets_overlap(&n.subnet6, s6)) {
            bail!("invalid pool request: Pool overlaps with other one on this address space");
        }
    }
    let subnet6_auto = explicit6.is_none();
    let ipv6 = opts.ipv6 || explicit6.is_some();
    let (subnet6, gateway6) = if ipv6 {
        let (s6, g6) = explicit6.unwrap_or_else(|| {
            let b = hex::decode(&util::random_id_stable(&id, "ipv6")[..10]).unwrap_or_default();
            (format!("fd{:02x}:{:02x}{:02x}:{:02x}{:02x}::/64", b[0], b[1], b[2], b[3], b[4]), None)
        });
        let g6 = g6.map_or_else(|| default_gateway(&s6), Ok)?;
        (s6, g6)
    } else {
        (String::new(), String::new())
    };
    let bridge = match options.get(BRIDGE_NAME_OPTION).filter(|_| driver == "bridge") {
        Some(b) => {
            if b.is_empty() || b.len() > 15 {
                bail!("invalid bridge name {:?}", b);
            }
            if list()?.iter().any(|o| &o.bridge == b) {
                bail!("bridge name {} is already in use", b);
            }
            b.clone()
        }
        None if driver == "bridge" || driver == "overlay" => format!("fdk-{}", &id[..11]),
        None => String::new(),
    };
    let n = Network {
        bridge,
        attachable: opts.attachable,
        ingress: opts.ingress,
        id,
        name: name.into(),
        driver: driver.clone(),
        options,
        ipam_driver: opts.ipam_driver.clone(),
        ipam_pool,
        subnet_auto,
        subnet6_auto,
        subnet,
        gateway,
        created: util::now_nanos(),
        labels: opts.labels,
        internal: opts.internal,
        ipv6,
        subnet6,
        gateway6,
    };
    if n.is_remote() {
        let mut v4 = json!({"AddressSpace": "", "Pool": n.subnet, "Gateway": format!("{}/{}", n.gateway, n.prefix().1)});
        if v4["Gateway"] == "/" {
            v4["Gateway"] = json!("");
        }
        let v6 = if n.ipv6 { json!([{"AddressSpace": "", "Pool": n.subnet6, "Gateway": format!("{}/{}", n.gateway6, n.prefix6().map(|p| p.1).unwrap_or(64))}]) } else { json!([]) };
        crate::plugins::get(&n.driver, "NetworkDriver")?.call(
            "NetworkDriver.CreateNetwork",
            &json!({"NetworkID": n.id, "Options": {"com.docker.network.generic": n.options, "com.docker.network.enable_ipv6": n.ipv6}, "IPv4Data": [v4], "IPv6Data": v6}),
        )?;
    }
    fs::create_dir_all(net_root())?;
    util::write_json(&net_root().join(format!("{}.json", name)), &n)?;
    crate::events::emit("network", "create", &n.id, &[("name", name), ("type", &n.driver)]);
    Ok(n)
}

pub fn remove(name: &str) -> Result<()> {
    let n = find(name)?;
    if !n.is_user_defined() || builtin(&n.name).is_some() {
        bail!("{} is a pre-defined network and cannot be removed", n.name);
    }
    if n.driver == "overlay" && crate::swarm::is_worker() {
        bail!("{}", crate::swarm::WORKER_ERR);
    }
    if n.driver == "overlay" && crate::swarm::is_manager() {
        if crate::swarm::forward("network_remove", json!([name]))?.is_some() {
            return Ok(());
        }
        remove_network(n)?;
        crate::swarm::networks_changed()?;
        return crate::swarm::commit();
    }
    remove_network(n)
}

pub fn remove_replica(name: &str) -> Result<()> {
    remove_network(find(name)?)
}

fn remove_network(n: Network) -> Result<()> {
    if crate::swarm::active() && crate::swarm::network_in_use(&n.id) {
        bail!("rpc error: code = FailedPrecondition desc = network {} is in use by service", n.id);
    }
    for c in container::list_live()? {
        if c.running() && c.endpoints().iter().any(|e| e.network == n.name) {
            bail!("error while removing network: network {} has active endpoints (name:\"{}\" id:\"{}\")", n.name, c.name, &c.id[..12]);
        }
    }
    if n.is_remote() {
        crate::plugins::get(&n.driver, "NetworkDriver")?.call("NetworkDriver.DeleteNetwork", &json!({"NetworkID": n.id}))?;
    }
    if n.uses_ipam_plugin() {
        if let Ok(ipam) = crate::plugins::get(&n.ipam_driver, "IpamDriver") {
            let _ = ipam.call("IpamDriver.ReleaseAddress", &json!({"PoolID": n.ipam_pool, "Address": n.gateway}));
            let _ = ipam.call("IpamDriver.ReleasePool", &json!({"PoolID": n.ipam_pool}));
        }
    }
    let _l = net_lock()?;
    fs::remove_file(net_root().join(format!("{}.json", n.name)))?;
    let _ = crate::rootless::in_bridge_netns(|| {
        if n.bridge.is_empty() {
            return Ok(());
        }
        let mut nl = Netlink::open()?;
        for dev in [n.bridge.clone(), n.vxlan_name()] {
            if let Some(idx) = if_index(&dev) {
                let _ = nl.delete_link(idx);
            }
        }
        let _ = iptables_nat(&n, false);
        Ok(())
    });
    crate::events::emit("network", "destroy", &n.id, &[("name", &n.name), ("type", "bridge")]);
    let _ = fs::remove_file(net_root().join(format!("{}.leases.json", n.name)));
    Ok(())
}

pub fn run_iptables(args: &[&str]) -> Result<bool> {
    run_tables(&["iptables", "iptables-nft", "iptables-legacy"], args)
}

fn run_ip6tables(args: &[&str]) -> Result<bool> {
    run_tables(&["ip6tables", "ip6tables-nft", "ip6tables-legacy"], args)
}

fn run_tables(bins: &[&str], args: &[&str]) -> Result<bool> {
    let bin = bins
        .iter()
        .find(|b| which(b))
        .ok_or_else(|| anyhow!("{} not found", bins[0]))?;
    let st = Command::new(bin)
        .args(["-w"])
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    Ok(st.success())
}

pub fn which(bin: &str) -> bool {
    std::env::var("PATH")
        .unwrap_or_else(|_| "/usr/sbin:/usr/bin:/sbin:/bin".into())
        .split(':')
        .any(|d| std::path::Path::new(d).join(bin).exists())
}

fn iptables_nat(n: &Network, add: bool) -> Result<()> {
    let off = |k: &str| n.options.get(k).is_some_and(|v| v == "false");
    let rule = ["POSTROUTING", "-s", &n.subnet, "!", "-o", &n.bridge, "-j", "MASQUERADE"];
    let exists = run_iptables(&[&["-t", "nat", "-C"], &rule[..]].concat())?;
    if add && !exists && !off(MASQUERADE_OPTION) {
        run_iptables(&[&["-t", "nat", "-A"], &rule[..]].concat())?;
    } else if !add && exists {
        run_iptables(&[&["-t", "nat", "-D"], &rule[..]].concat())?;
    }
    let fwd_in = ["FORWARD", "-o", &n.bridge, "-j", "ACCEPT"];
    let fwd_out = ["FORWARD", "-i", &n.bridge, "-j", "ACCEPT"];
    let icc_drop = ["FORWARD", "-i", &n.bridge, "-o", &n.bridge, "-j", "DROP"];
    let mut rules = vec![&fwd_in[..], &fwd_out[..]];
    if off(ICC_OPTION) || !add {
        rules.push(&icc_drop[..]);
    }
    for r in rules {
        let exists = run_iptables(&[&["-C"], r].concat())?;
        if add && !exists {
            run_iptables(&[&["-I"], r].concat())?;
        } else if !add && exists {
            run_iptables(&[&["-D"], r].concat())?;
        }
    }
    if n.ipv6 && !n.subnet6.is_empty() {
        let rule6 = ["POSTROUTING", "-s", &n.subnet6, "!", "-o", &n.bridge, "-j", "MASQUERADE"];
        let exists = run_ip6tables(&[&["-t", "nat", "-C"], &rule6[..]].concat()).unwrap_or(false);
        if add && !exists {
            run_ip6tables(&[&["-t", "nat", "-A"], &rule6[..]].concat())?;
        } else if !add && exists {
            run_ip6tables(&[&["-t", "nat", "-D"], &rule6[..]].concat())?;
        }
    }
    Ok(())
}

pub fn leases_of(n: &Network) -> Result<BTreeMap<String, String>> {
    Ok(util::read_json_optional(&leases_path(n))?.unwrap_or_default())
}

pub fn set_leases(n: &Network, leases: &BTreeMap<String, String>) -> Result<()> {
    let _l = net_lock()?;
    fs::create_dir_all(net_root())?;
    util::write_json(&leases_path(n), leases)
}

pub fn adopt(n: &Network) -> Result<()> {
    let _l = net_lock()?;
    if find(&n.name).map(|cur| cur.id == n.id).unwrap_or(false) {
        return Ok(());
    }
    fs::create_dir_all(net_root())?;
    util::write_json(&net_root().join(format!("{}.json", n.name)), n)
}

pub fn ensure_bridge_index(n: &Network) -> Result<i32> {
    ensure_bridge_local(n)
}

pub fn ensure_bridge(n: &Network) -> Result<()> {
    if n.is_remote() {
        return Ok(());
    }
    crate::rootless::in_bridge_netns(|| ensure_bridge_local(n).map(|_| ()))
}

fn ensure_bridge_local(n: &Network) -> Result<i32> {
    if let Some(idx) = if_index(&n.bridge) {
        return Ok(idx);
    }
    let _l = net_lock()?;
    if let Some(idx) = if_index(&n.bridge) {
        return Ok(idx);
    }
    if !find(&n.name).map(|cur| cur.id == n.id).unwrap_or(false) {
        bail!("network {} not found", n.name);
    }
    let mut nl = Netlink::open()?;
    nl.create_bridge(&n.bridge, n.mtu()).context("create bridge")?;
    let idx = if_index(&n.bridge).ok_or_else(|| anyhow!("bridge vanished"))?;
    let (_, len) = n.prefix();
    nl.add_addr(idx, n.gateway_ip(), len)?;
    if let (Some((_, len6)), Some(gw6)) = (n.prefix6(), n.gateway6_ip()) {
        let _ = fs::write(format!("/proc/sys/net/ipv6/conf/{}/disable_ipv6", n.bridge), "0");
        nl.add_addr6(idx, gw6, len6)?;
        let _ = fs::write("/proc/sys/net/ipv6/conf/all/forwarding", "1");
    }
    nl.set_up(idx)?;
    let _ = fs::write("/proc/sys/net/ipv4/ip_forward", "1");
    if !n.internal {
        if let Err(e) = iptables_nat(n, true) {
            eprintln!("WARNING: outbound NAT not configured: {}", e);
        }
    }
    Ok(idx)
}

fn leases_path(n: &Network) -> PathBuf {
    net_root().join(format!("{}.leases.json", n.name))
}

/// A swarm task's address is leased to the task first and passes to its container.
fn passes_to(owner: &str, cid: &str) -> bool {
    owner.strip_prefix("task-").is_some_and(|task| Container::load(cid).is_ok_and(|c| c.spec.labels.get("com.docker.swarm.task.id").is_some_and(|id| id == task)))
}

fn pick_address(n: &Network, leases: &BTreeMap<String, String>, cid: &str, block: Option<Block>, gateway: IpAddr, requested: Option<IpAddr>) -> Result<IpAddr> {
    let block = block.ok_or_else(|| anyhow!("network {} has an invalid subnet", n.name))?;
    let Some(ip) = requested else {
        let family = if gateway.is_ipv4() { "IPv4" } else { "IPv6" };
        return block.free_host(|ip| ip == gateway || leases.contains_key(&ip.to_string())).ok_or_else(|| anyhow!("no available {} addresses on this network's address pools", family));
    };
    if !block.contains(ip) {
        return Err(crate::errdefs::invalid_parameter(format!("no configured subnet or ip-range contain the IP address {}", ip)));
    }
    if !block.is_host(ip) || ip == gateway || leases.get(&ip.to_string()).is_some_and(|owner| !passes_to(owner, cid)) {
        bail!("Address already in use");
    }
    Ok(ip)
}

pub fn allocate(n: &Network, cid: &str, req4: Option<Ipv4Addr>, req6: Option<Ipv6Addr>) -> Result<(Ipv4Addr, Option<Ipv6Addr>)> {
    if n.uses_ipam_plugin() {
        let ipam = crate::plugins::get(&n.ipam_driver, "IpamDriver")?;
        let r = ipam.call("IpamDriver.RequestAddress", &json!({"PoolID": n.ipam_pool, "Address": req4.map(|i| i.to_string()).unwrap_or_default(), "Options": {}}))?;
        let addr = r["Address"].as_str().unwrap_or_default().split('/').next().unwrap_or_default().to_string();
        let ip: Ipv4Addr = addr.parse().with_context(|| format!("{}: invalid address {}", n.ipam_driver, addr))?;
        let _l = net_lock()?;
        let mut leases = leases_of(n)?;
        leases.insert(ip.to_string(), cid.to_string());
        fs::create_dir_all(net_root())?;
        util::write_json(&leases_path(n), &leases)?;
        return Ok((ip, None));
    }
    let _l = net_lock()?;
    let mut leases = leases_of(n)?;
    // Drop leases whose owner is gone. Only the owners are loaded (O(leases),
    // not O(stored containers)); an owner with several leases is checked once.
    let mut live: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    for owner in leases.values().filter(|owner| owner.as_str() != cid) {
        if let std::collections::hash_map::Entry::Vacant(entry) = live.entry(owner.clone()) {
            entry.insert(container::holds_leases(owner)? || crate::swarm::lease_owner_live(owner));
        }
    }
    leases.retain(|_, owner| owner != cid && live[owner]);
    let (base, len) = n.prefix();
    let ip = match pick_address(n, &leases, cid, Block::new(base.into(), len.into()), n.gateway_ip().into(), req4.map(IpAddr::V4))? {
        IpAddr::V4(ip) => ip,
        IpAddr::V6(ip) => bail!("{} is not an IPv4 address", ip),
    };
    leases.insert(ip.to_string(), cid.to_string());
    let ip6 = match n.prefix6() {
        Some((base, len)) => {
            let gateway = n.gateway6_ip().unwrap_or(base);
            let ip = match pick_address(n, &leases, cid, Block::new(base.into(), len.into()), gateway.into(), req6.map(IpAddr::V6))? {
                IpAddr::V6(ip) => ip,
                IpAddr::V4(ip) => bail!("{} is not an IPv6 address", ip),
            };
            leases.insert(ip.to_string(), cid.to_string());
            Some(ip)
        }
        None => None,
    };
    fs::create_dir_all(net_root())?;
    util::write_json(&leases_path(n), &leases)?;
    Ok((ip, ip6))
}

pub fn release_ip(net_name: &str, cid: &str) {
    if let Ok(n) = find(net_name) {
        if let Ok(_l) = net_lock() {
            let Ok(mut leases) = leases_of(&n) else { return };
            if n.uses_ipam_plugin() {
                if let Ok(ipam) = crate::plugins::get(&n.ipam_driver, "IpamDriver") {
                    for (ip, owner) in &leases {
                        if owner == cid {
                            let _ = ipam.call("IpamDriver.ReleaseAddress", &json!({"PoolID": n.ipam_pool, "Address": ip}));
                        }
                    }
                }
            }
            leases.retain(|_, v| v != cid);
            let _ = util::write_json(&leases_path(&n), &leases);
        }
    }
}

pub fn release_all(c: &Container) {
    for n in c.network_names() {
        release_ip(&n, &c.id);
    }
    for e in &c.state.endpoints {
        release_ip(&e.network, &c.id);
    }
}

pub fn mac_for(ip: Ipv4Addr) -> [u8; 6] {
    let o = ip.octets();
    [0x02, 0x42, o[0], o[1], o[2], o[3]]
}

pub fn mac_string(m: [u8; 6]) -> String {
    m.iter().map(|b| format!("{:02x}", b)).collect::<Vec<_>>().join(":")
}

pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let (separator, width) = match *s.as_bytes().get(2)? {
        b @ (b':' | b'-') => (b as char, 2),
        _ => ('.', 4),
    };
    let group = |x: &str| (x.len() == width && x.bytes().all(|b| b.is_ascii_hexdigit())).then(|| x.to_string());
    let digits = s.split(separator).map(group).collect::<Option<String>>()?;
    hex::decode(digits).ok()?.try_into().ok()
}

#[derive(Clone)]
pub struct Endpoint {
    pub network: Network,
    pub ifname: String,
    pub host_veth: String,
    pub ip: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Ipv4Addr,
    pub ip6: Option<(Ipv6Addr, u8)>,
    pub gateway6: Option<Ipv6Addr>,
    pub mac: [u8; 6],
    pub aliases: Vec<String>,
    pub link_local: Vec<std::net::IpAddr>,
}

impl Endpoint {
    pub fn state(&self) -> EndpointState {
        EndpointState {
            network: self.network.name.clone(),
            ifname: self.ifname.clone(),
            host_veth: self.host_veth.clone(),
            ip: self.ip.to_string(),
            prefix_len: self.prefix,
            gateway: self.gateway.to_string(),
            ipv6: self.ip6.map(|(v, _)| v.to_string()).unwrap_or_default(),
            prefix6: self.ip6.map(|(_, l)| l).unwrap_or(0),
            gateway6: self.gateway6.map(|g| g.to_string()).unwrap_or_default(),
            mac: mac_string(self.mac),
            aliases: self.aliases.clone(),
            link_local: self.link_local.iter().map(|a| a.to_string()).collect(),
        }
    }
}

pub fn prepare_endpoint(n: &Network, cid: &str, ifname: &str, att: &NetAttach, mac: Option<[u8; 6]>) -> Result<Endpoint> {
    let req4 = if att.ipv4.is_empty() { None } else { Some(att.ipv4.parse().with_context(|| format!("invalid IPv4 address {}", att.ipv4))?) };
    let req6 = if att.ipv6.is_empty() { None } else { Some(att.ipv6.parse().with_context(|| format!("invalid IPv6 address {}", att.ipv6))?) };
    let (ip, ip6) = allocate(n, cid, req4, req6)?;
    let suffix = &util::random_id()[..7];
    let (_, prefix) = n.prefix();
    Ok(Endpoint {
        network: n.clone(),
        ifname: ifname.to_string(),
        host_veth: format!("veth{}", suffix),
        ip,
        prefix,
        gateway: n.gateway_ip(),
        ip6: ip6.and_then(|v| n.prefix6().map(|(_, l)| (v, l))),
        gateway6: n.gateway6_ip(),
        mac: mac.unwrap_or_else(|| mac_for(ip)),
        aliases: att.aliases.clone(),
        link_local: att.link_local.iter().map(|a| a.parse().with_context(|| format!("invalid link-local address {}", a))).collect::<Result<_>>()?,
    })
}

fn attach_remote(ep: &Endpoint, pid: i32, cid: &str) -> Result<()> {
    let n = &ep.network;
    let drv = crate::plugins::get(&n.driver, "NetworkDriver")?;
    let eid = endpoint_id(cid, n);
    let mut iface = json!({"Address": format!("{}/{}", ep.ip, ep.prefix), "MacAddress": mac_string(ep.mac)});
    if let Some((v6, l6)) = ep.ip6 {
        iface["AddressIPv6"] = json!(format!("{}/{}", v6, l6));
    }
    drv.call("NetworkDriver.CreateEndpoint", &json!({"NetworkID": n.id, "EndpointID": eid, "Interface": iface, "Options": {}}))?;
    let join = drv.call("NetworkDriver.Join", &json!({"NetworkID": n.id, "EndpointID": eid, "SandboxKey": format!("/proc/{}/ns/net", pid), "Options": {}}))?;
    let src = join["InterfaceName"]["SrcName"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| anyhow!("{}: Join returned no interface", n.driver))?;
    let idx = if_index(src).ok_or_else(|| anyhow!("{}: interface {} not found", n.driver, src))?;
    let mut nl = Netlink::open()?;
    nl.move_to_ns(idx, pid, &ep.ifname).context("move plugin interface into container")?;
    Ok(())
}

pub fn detach_remote(c: &Container) {
    for e in &c.state.endpoints {
        if let Ok(n) = find(&e.network) {
            if n.is_remote() {
                if let Ok(drv) = crate::plugins::get(&n.driver, "NetworkDriver") {
                    let eid = endpoint_id(&c.id, &n);
                    let _ = drv.call("NetworkDriver.Leave", &json!({"NetworkID": n.id, "EndpointID": eid}));
                    let _ = drv.call("NetworkDriver.DeleteEndpoint", &json!({"NetworkID": n.id, "EndpointID": eid}));
                }
            }
        }
    }
}

pub fn attach_endpoint_for(ep: &Endpoint, pid: i32, cid: &str) -> Result<()> {
    if ep.network.is_remote() {
        return attach_remote(ep, pid, cid);
    }
    attach_endpoint(ep, pid)
}

pub fn attach_endpoint(ep: &Endpoint, pid: i32) -> Result<()> {
    crate::rootless::in_bridge_netns(|| {
        let bridge = ensure_bridge_local(&ep.network)?;
        let mut nl = Netlink::open()?;
        nl.create_veth_into(&ep.host_veth, bridge, &ep.ifname, pid, ep.mac, ep.network.mtu()).context("create veth")?;
        if ep.network.driver == "overlay" {
            if let Some(idx) = if_index(&ep.host_veth) {
                nl.set_hairpin(idx).context("enable hairpin mode")?;
            }
        }
        Ok(())
    })
}

pub fn configure_inside(eps: &[Endpoint], set_lo: bool) -> Result<()> {
    let mut nl = Netlink::open()?;
    if set_lo {
        if let Some(lo) = if_index("lo") {
            nl.set_up(lo)?;
        }
    }
    for (i, ep) in eps.iter().enumerate() {
        let idx = if_index(&ep.ifname).ok_or_else(|| anyhow!("container interface {} missing", ep.ifname))?;
        nl.add_addr(idx, ep.ip, ep.prefix)?;
        if let Some((v6, l6)) = ep.ip6 {
            let _ = fs::write(format!("/proc/sys/net/ipv6/conf/{}/disable_ipv6", ep.ifname), "0");
            nl.add_addr6(idx, v6, l6)?;
        }
        for a in &ep.link_local {
            match a {
                std::net::IpAddr::V4(v4) => nl.add_addr(idx, *v4, 16)?,
                std::net::IpAddr::V6(v6) => nl.add_addr6(idx, *v6, 64)?,
            }
        }
        nl.set_up(idx)?;
        if i == 0 && set_lo {
            nl.add_default_route(ep.gateway)?;
            if let (Some(_), Some(g6)) = (ep.ip6, ep.gateway6) {
                nl.add_default_route6(g6)?;
            }
        }
    }
    Ok(())
}

pub fn in_netns<F: FnOnce() -> Result<()>>(pid: i32, f: F) -> Result<()> {
    let (r, w) = util::pipe_cloexec()?;
    let child = unsafe { libc::fork() };
    if child < 0 {
        bail!("fork: {}", util::errno());
    }
    if child == 0 {
        util::close(r);
        let res = (|| -> Result<()> {
            let ns = util::cstr(&format!("/proc/{}/ns/net", pid));
            let fd = util::check(unsafe { libc::open(ns.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) }, "open netns")?;
            util::check(unsafe { libc::setns(fd, libc::CLONE_NEWNET) }, "setns")?;
            f()
        })();
        if let Err(e) = res {
            let _ = util::write_all_fd(w, format!("{:#}", e).as_bytes());
        }
        unsafe { libc::_exit(0) };
    }
    util::close(w);
    let msg = util::read_to_end_fd(r);
    util::close(r);
    let mut st = 0;
    unsafe { libc::waitpid(child, &mut st, 0) };
    if !msg.is_empty() {
        bail!("{}", String::from_utf8_lossy(&msg));
    }
    Ok(())
}

pub fn connect(c: &Container, n: &Network, att: NetAttach) -> Result<()> {
    if c.on_network(&n.name) {
        bail!("endpoint with name {} already exists in network {}", c.name, n.name);
    }
    if matches!(c.spec.network.as_str(), "host" | "none") || c.spec.network.starts_with("container:") {
        bail!("container cannot be disconnected from host network or connected to host network");
    }
    if c.running() {
        let ifname = (0..64).map(|i| format!("eth{}", i)).find(|n| !c.state.endpoints.iter().any(|e| &e.ifname == n)).unwrap_or_else(|| "eth9".into());
        let ep = prepare_endpoint(n, &c.id, &ifname, &att, None)?;
        let res = attach_endpoint_for(&ep, c.state.pid, &c.id).and_then(|_| {
            let e2 = ep.clone();
            in_netns(c.state.pid, move || configure_inside(std::slice::from_ref(&e2), false))
        });
        if let Err(e) = res {
            release_ip(&n.name, &c.id);
            return Err(e);
        }
        c.update_state(|s| s.endpoints.push(ep.state()))?;
    }
    c.update_config(|current| {
        if current.on_network(&n.name) {
            bail!("endpoint with name {} already exists in network {}", current.name, n.name);
        }
        if matches!(current.spec.network.as_str(), "host" | "none") || current.spec.network.starts_with("container:") {
            bail!("container cannot be disconnected from host network or connected to host network");
        }
        current.spec.extra_networks.push(att);
        Ok(())
    })?;
    crate::events::emit("network", "connect", &n.id, &[("container", &c.id), ("name", &n.name), ("type", "bridge")]);
    Ok(())
}

pub fn disconnect(c: &Container, n: &Network) -> Result<()> {
    if !c.on_network(&n.name) {
        bail!("container {} is not connected to network {}", c.id, n.name);
    }
    if c.running() {
        if let Some(ep) = c.state.endpoints.iter().find(|e| e.network == n.name).cloned() {
            if n.is_remote() {
                let mut only = c.clone();
                only.state.endpoints = vec![ep.clone()];
                detach_remote(&only);
            }
            let ifname = ep.ifname.clone();
            in_netns(c.state.pid, move || {
                let mut nl = Netlink::open()?;
                if let Some(idx) = if_index(&ifname) {
                    nl.delete_link(idx)?;
                }
                Ok(())
            })?;
            c.update_state(|s| s.endpoints.retain(|e| e.network != n.name))?;
        }
        release_ip(&n.name, &c.id);
    }
    c.update_config(|cc| {
        if !cc.on_network(&n.name) {
            bail!("container {} is not connected to network {}", cc.id, n.name);
        }
        if cc.spec.network == n.name {
            match cc.spec.extra_networks.first().cloned() {
                Some(next) => {
                    cc.spec.extra_networks.remove(0);
                    cc.spec.network = next.name;
                    cc.spec.network_aliases = next.aliases;
                    cc.spec.ip = next.ipv4;
                    cc.spec.ip6 = next.ipv6;
                }
                None => {
                    cc.spec.network = "none".into();
                    cc.spec.network_aliases.clear();
                }
            }
        } else {
            cc.spec.extra_networks.retain(|e| e.name != n.name);
        }
        Ok(())
    })?;
    crate::events::emit("network", "disconnect", &n.id, &[("container", &c.id), ("name", &n.name), ("type", "bridge")]);
    Ok(())
}

pub fn parse_publish(spec: &str) -> Result<Vec<PortBinding>> {
    let (body, proto) = match spec.rsplit_once('/') {
        Some((b, p)) => (b, p.to_string()),
        None => (spec, "tcp".to_string()),
    };
    let parts: Vec<&str> = body.split(':').collect();
    let (ip, host, ctr) = match parts.len() {
        1 => ("", "", parts[0]),
        2 => ("", parts[0], parts[1]),
        3 => (parts[0], parts[1], parts[2]),
        _ => bail!("invalid publish spec {}", spec),
    };
    let range = |s: &str| -> Result<(u16, u16)> {
        let (a, b) = s.split_once('-').unwrap_or((s, s));
        let (a, b) = (a.parse()?, b.parse()?);
        if b < a {
            bail!("invalid range specified for port: {}", s);
        }
        Ok((a, b))
    };
    if ctr.is_empty() {
        bail!("no port specified: {}<empty>", spec);
    }
    let (c0, c1) = range(ctr).with_context(|| format!("invalid containerPort: {}", ctr))?;
    let (h0, h1) = if host.is_empty() { (0, 0) } else { range(host).with_context(|| format!("invalid hostPort: {}", host))? };
    if !host.is_empty() && c0 != c1 && h1 - h0 != c1 - c0 {
        bail!("invalid ranges specified for container and host Ports: {} and {}", ctr, host);
    }
    let mut out = Vec::new();
    for (i, cp) in (c0..=c1).enumerate() {
        out.push(PortBinding {
            host_ip: ip.to_string(),
            host_port: if h0 == 0 { 0 } else { h0 + i as u16 },
            container_port: cp,
            proto: proto.clone(),
            ipv6: false,
        });
    }
    Ok(out)
}

pub fn copy_close(mut from: TcpStream, mut to: TcpStream) {
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if to.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
        }
    }
    let _ = to.shutdown(Shutdown::Write);
    let _ = from.shutdown(Shutdown::Read);
}

fn bind_v6only(port: u16, target: u16, udp: bool) -> std::io::Result<Listener> {
    use std::os::fd::FromRawFd;
    unsafe {
        let fd = libc::socket(libc::AF_INET6, if udp { libc::SOCK_DGRAM } else { libc::SOCK_STREAM } | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let one: libc::c_int = 1;
        let sz = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        libc::setsockopt(fd, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, &one as *const _ as *const libc::c_void, sz);
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, &one as *const _ as *const libc::c_void, sz);
        let mut sa: libc::sockaddr_in6 = std::mem::zeroed();
        sa.sin6_family = libc::AF_INET6 as libc::sa_family_t;
        sa.sin6_port = port.to_be();
        if libc::bind(fd, &sa as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t) < 0 || (!udp && libc::listen(fd, 1024) < 0) {
            let e = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        Ok(if udp { Listener::Udp(UdpSocket::from_raw_fd(fd), target) } else { Listener::Tcp(TcpListener::from_raw_fd(fd), target) })
    }
}

pub fn bind_ports(ports: &mut [PortBinding]) -> Result<Vec<Listener>> {
    let mut out = Vec::new();
    for p in ports.iter_mut() {
        let ip = if p.host_ip.is_empty() { "0.0.0.0" } else { &p.host_ip };
        let addr = format!("{}:{}", ip, p.host_port);
        if p.proto == "udp" {
            let s = UdpSocket::bind(&addr)
                .with_context(|| format!("Bind for {} failed: port is already allocated", addr))?;
            p.host_port = s.local_addr()?.port();
            out.push(Listener::Udp(s, p.container_port));
        } else {
            let l = TcpListener::bind(&addr)
                .with_context(|| format!("Bind for {} failed: port is already allocated", addr))?;
            p.host_port = l.local_addr()?.port();
            out.push(Listener::Tcp(l, p.container_port));
        }
        if p.host_ip.is_empty() {
            p.ipv6 = match bind_v6only(p.host_port, p.container_port, p.proto == "udp") {
                Ok(l) => {
                    out.push(l);
                    true
                }
                Err(_) => false,
            };
        }
    }
    Ok(out)
}

pub enum Listener {
    Tcp(TcpListener, u16),
    Udp(UdpSocket, u16),
}

fn enter_netns(fd: Option<i32>) {
    if let Some(fd) = fd {
        unsafe { libc::setns(fd, libc::CLONE_NEWNET) };
    }
}

pub fn serve_ports(listeners: Vec<Listener>, target: Ipv4Addr, netns: Option<i32>) {
    for l in listeners {
        match l {
            Listener::Tcp(l, port) => {
                std::thread::spawn(move || {
                    for conn in l.incoming().flatten() {
                        std::thread::spawn(move || {
                            enter_netns(netns);
                            if let Ok(up) = TcpStream::connect((target, port)) {
                                let _ = conn.set_nodelay(true);
                                let _ = up.set_nodelay(true);
                                let (c2, u2) = match (conn.try_clone(), up.try_clone()) {
                                    (Ok(a), Ok(b)) => (a, b),
                                    _ => return,
                                };
                                let t = std::thread::spawn(move || copy_close(c2, u2));
                                copy_close(up, conn);
                                let _ = t.join();
                            }
                        });
                    }
                });
            }
            Listener::Udp(sock, port) => {
                std::thread::spawn(move || {
                    let sock = Arc::new(sock);
                    let peers: Arc<Mutex<BTreeMap<String, Arc<UdpSocket>>>> = Default::default();
                    let mut buf = vec![0u8; 65536];
                    while let Ok((n, from)) = sock.recv_from(&mut buf) {
                        let key = from.to_string();
                        let up = {
                            let mut m = peers.lock().unwrap();
                            if let Some(u) = m.get(&key) {
                                u.clone()
                            } else {
                                let u = match std::thread::spawn(move || {
                                    enter_netns(netns);
                                    UdpSocket::bind("0.0.0.0:0")
                                })
                                .join()
                                .unwrap_or_else(|_| Err(std::io::Error::other("bind thread failed")))
                                    .and_then(|u| u.connect((target, port)).map(|_| u))
                                {
                                    Ok(u) => Arc::new(u),
                                    Err(_) => continue,
                                };
                                m.insert(key.clone(), u.clone());
                                let (s2, u2, p2) = (sock.clone(), u.clone(), peers.clone());
                                std::thread::spawn(move || {
                                    let _ = u2.set_read_timeout(Some(std::time::Duration::from_secs(180)));
                                    let mut b = vec![0u8; 65536];
                                    while let Ok(n) = u2.recv(&mut b) {
                                        let _ = s2.send_to(&b[..n], from);
                                    }
                                    p2.lock().unwrap().remove(&key);
                                });
                                u
                            }
                        };
                        let _ = up.send(&buf[..n]);
                    }
                });
            }
        }
    }
}

pub fn host_resolv(dns: &[String], search: &[String], options: &[String], ipv6: bool) -> String {
    let mut out = String::new();
    let options_line = if options.is_empty() { String::new() } else { format!("options {}\n", options.join(" ")) };
    if !dns.is_empty() {
        for d in dns {
            out.push_str(&format!("nameserver {}\n", d));
        }
        if !search.is_empty() {
            out.push_str(&format!("search {}\n", search.join(" ")));
        }
        out.push_str(&options_line);
        return out;
    }
    let host = ["/run/systemd/resolve/resolv.conf", "/etc/resolv.conf"]
        .iter()
        .filter_map(|p| fs::read_to_string(p).ok())
        .find(|s| s.lines().any(|l| l.starts_with("nameserver") && !l.contains(" 127.")))
        .unwrap_or_default();
    resolv_from_host(&host, search, options, ipv6)
}

/// moby's `TransformForLegacyNw`: a container cannot reach the host's loopback,
/// nor an IPv6 server from a network without IPv6.
fn usable_nameserver(server: &str, ipv6: bool) -> bool {
    let address = server.trim().split(['%', ' ', '\t']).next().unwrap_or_default();
    address.parse::<std::net::IpAddr>().is_ok_and(|ip| !ip.to_canonical().is_loopback() && (ip.is_ipv4() || ipv6))
}

/// `host_resolv` without `--dns`: the host's resolv.conf `host` with its
/// loopback nameservers dropped and `search`/`options` overriding the host's.
fn resolv_from_host(host: &str, search: &[String], options: &[String], ipv6: bool) -> String {
    let mut nameservers = String::new();
    let mut host_search = None;
    let mut host_options: Vec<&str> = Vec::new();
    let mut others = String::new();
    for line in host.lines() {
        let t = line.trim();
        if let Some(server) = t.strip_prefix("nameserver") {
            if usable_nameserver(server, ipv6) {
                nameservers.push_str(&format!("{}\n", line));
            }
        } else if let Some(s) = t.strip_prefix("search") {
            host_search = Some(s.trim());
        } else if let Some(o) = t.strip_prefix("options") {
            host_options.push(o.trim());
        } else {
            others.push_str(&format!("{}\n", line));
        }
    }
    if nameservers.is_empty() {
        nameservers.push_str("nameserver 8.8.8.8\nnameserver 8.8.4.4\n");
        if ipv6 {
            nameservers.push_str("nameserver 2001:4860:4860::8888\nnameserver 2001:4860:4860::8844\n");
        }
    }
    let mut out = nameservers;
    if !search.is_empty() {
        out.push_str(&format!("search {}\n", search.join(" ")));
    } else if let Some(s) = host_search {
        out.push_str(&format!("search {}\n", s));
    }
    if !options.is_empty() {
        out.push_str(&format!("options {}\n", options.join(" ")));
    } else if !host_options.is_empty() {
        out.push_str(&format!("options {}\n", host_options.join(" ")));
    }
    out.push_str(&others);
    out
}

pub fn embedded_resolv(upstream: &str, search: &[String], options: &[String]) -> String {
    let mut out = format!("nameserver {}\n", crate::dns::RESOLVER);
    let host_search: Vec<&str> = upstream.lines().filter_map(|l| l.trim().strip_prefix("search")).collect();
    if !search.is_empty() {
        out.push_str(&format!("search {}\n", search.join(" ")));
    } else if let Some(s) = host_search.first() {
        out.push_str(&format!("search {}\n", s.trim()));
    }
    if options.is_empty() {
        out.push_str("options ndots:0\n");
    } else {
        out.push_str(&format!("options {}\n", options.join(" ")));
    }
    out
}

pub fn uses_embedded_dns(c: &Container) -> bool {
    c.attachments().iter().any(|a| a.name != DEFAULT_NETWORK)
}

fn extra_host_lines(extra_hosts: &[String], gateway: &str) -> String {
    extra_hosts
        .iter()
        .filter_map(|h| h.split_once(':'))
        .map(|(name, addr)| format!("{}\t{}\n", if addr == HOST_GATEWAY { gateway } else { addr }, name))
        .collect()
}

pub fn host_network_hosts(hosts: &str, extra_hosts: &[String]) -> Result<String> {
    let gateway = match crate::vmguest::host_address() {
        Some(ip) => ip.to_string(),
        None if extra_hosts.iter().any(|h| h.split_once(':').is_some_and(|(_, addr)| addr == HOST_GATEWAY)) => {
            let bridge = default_bridge();
            ensure_bridge(&bridge)?;
            bridge.gateway
        }
        None => String::new(),
    };
    let separator = if hosts.is_empty() || hosts.ends_with('\n') { "" } else { "\n" };
    Ok(format!("{hosts}{separator}{}", extra_host_lines(extra_hosts, &gateway)))
}

pub fn hosts_file(c: &Container, own: &[EndpointState], links: &str) -> String {
    let mut s = String::from(
        "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\nfe00::\tip6-localnet\nff00::\tip6-mcastprefix\nff02::1\tip6-allnodes\nff02::2\tip6-allrouters\n",
    );
    let gw = crate::vmguest::host_address().map(|ip| ip.to_string()).or_else(|| own.first().map(|e| e.gateway.clone())).unwrap_or_default();
    s.push_str(&extra_host_lines(&c.spec.extra_hosts, &gw));
    s.push_str(links);
    let names = if c.spec.domainname.is_empty() { c.spec.hostname.clone() } else { format!("{}.{} {}", c.spec.hostname, c.spec.domainname, c.spec.hostname) };
    for e in own {
        s.push_str(&format!("{}\t{}\n", e.ip, names));
        if !e.ipv6.is_empty() {
            s.push_str(&format!("{}\t{}\n", e.ipv6, names));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_subnets_skip_default_and_bridge() {
        let routes = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
eth0\t00000000\t0100580A\t0003\t0\t0\t0\t00000000\n\
eth0\t0000580A\t00000000\t0001\t0\t0\t0\t0000FFFF\n\
fast-docker0\t0000580A\t00000000\t0001\t0\t0\t0\t0000FFFF\n\
eth1\t0041A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\n";
        assert_eq!(route_subnets(routes, "fast-docker0"), vec!["10.88.0.0/16", "192.168.65.0/24"]);
        assert_eq!(free_bridge_subnet(&route_subnets(routes, "fast-docker0")).as_deref(), Some("10.89.0.0/16"));
        assert_eq!(free_bridge_subnet(&[]).as_deref(), Some("10.88.0.0/16"));
    }

    #[test]
    fn host_network_keeps_the_host_entries_and_adds_extra_hosts() {
        let extra = ["probe.test:192.0.2.9".to_string(), "v6.test:2001:db8::1".to_string()];
        assert_eq!(host_network_hosts("127.0.0.1\tlocalhost", &extra).unwrap(), "127.0.0.1\tlocalhost\n192.0.2.9\tprobe.test\n2001:db8::1\tv6.test\n");
        assert_eq!(host_network_hosts("127.0.0.1\tlocalhost\n", &[]).unwrap(), "127.0.0.1\tlocalhost\n");
    }

    #[test]
    fn subnet_overlap() {
        assert!(subnets_overlap("10.234.0.0/24", "10.234.0.0/24"));
        assert!(subnets_overlap("10.0.0.0/8", "10.234.5.0/24"));
        assert!(subnets_overlap("10.234.5.128/25", "10.234.5.0/24"));
        assert!(!subnets_overlap("10.234.0.0/24", "10.234.1.0/24"));
        assert!(!subnets_overlap("fd00::/64", "10.0.0.0/8"));
    }

    #[test]
    fn publish_specs() {
        let p = parse_publish("8080:80").unwrap();
        assert_eq!(p[0].host_port, 8080);
        assert_eq!(p[0].container_port, 80);
        assert_eq!(p[0].proto, "tcp");
        let p = parse_publish("127.0.0.1:53:53/udp").unwrap();
        assert_eq!(p[0].host_ip, "127.0.0.1");
        assert_eq!(p[0].proto, "udp");
        let p = parse_publish("80").unwrap();
        assert_eq!(p[0].host_port, 0);
        let p = parse_publish("9000-9002:7000-7002").unwrap();
        assert_eq!(p.len(), 3);
        assert_eq!(p[2].host_port, 9002);
        assert_eq!(p[2].container_port, 7002);
    }

    #[test]
    fn mac() {
        assert_eq!(mac_string(mac_for(Ipv4Addr::new(10, 88, 0, 2))), "02:42:0a:58:00:02");
    }
}

#[cfg(test)]
#[path = "bug_pbt/network_store.rs"]
mod bug_pbt_store;

#[cfg(test)]
#[path = "bug_pbt/network.rs"]
mod bug_pbt;

#[cfg(test)]
#[path = "bug_pbt/network_g4b.rs"]
mod bug_pbt_g4b;

#[cfg(test)]
#[path = "bug_pbt/network_g9.rs"]
mod bug_pbt_g9;

#[cfg(test)]
#[path = "bug_pbt/network_ipam.rs"]
mod bug_pbt_ipam;
