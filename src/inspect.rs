use crate::container::{Container, EndpointState, NetAttach};
use crate::image::Image;
use crate::network::{self, Network};
use crate::util;
use serde_json::{json, Map, Value};
use std::cell::Cell;

pub const LATEST_API_MINOR: u32 = 57;

thread_local! {
    static REQUEST_API_MINOR: Cell<u32> = const { Cell::new(LATEST_API_MINOR) };
}

pub fn set_request_api_minor(minor: u32) {
    REQUEST_API_MINOR.with(|v| v.set(minor));
}

pub fn api_at_least(minor: u32) -> bool {
    REQUEST_API_MINOR.with(|v| v.get() >= minor)
}

const TOP_LEVEL_ENDPOINT_FIELDS: [&str; 8] = ["EndpointID", "Gateway", "GlobalIPv6Address", "GlobalIPv6PrefixLen", "IPAddress", "IPPrefixLen", "IPv6Gateway", "MacAddress"];

fn port_map(c: &Container) -> Value {
    let mut m = Map::new();
    for e in &c.spec.exposed_ports {
        m.insert(e.clone(), Value::Null);
    }
    if c.running() {
        for p in &c.spec.ports {
            let key = format!("{}/{}", p.container_port, p.proto);
            for ip in p.host_ips() {
                let entry = json!({"HostIp": ip, "HostPort": p.host_port.to_string()});
                match m.get_mut(&key) {
                    Some(Value::Array(a)) => a.push(entry),
                    _ => {
                        m.insert(key.clone(), json!([entry]));
                    }
                }
            }
        }
    }
    Value::Object(m)
}

fn port_bindings(c: &Container) -> Value {
    let mut m = Map::new();
    for p in &c.spec.ports {
        let key = format!("{}/{}", p.container_port, p.proto);
        let entry = json!({"HostIp": p.host_ip, "HostPort": if p.host_port == 0 { String::new() } else { p.host_port.to_string() }});
        match m.get_mut(&key) {
            Some(Value::Array(a)) => a.push(entry),
            _ => {
                m.insert(key, json!([entry]));
            }
        }
    }
    Value::Object(m)
}

fn exposed(c: &Container) -> Value {
    let mut m = Map::new();
    for e in &c.spec.exposed_ports {
        m.insert(e.clone(), json!({}));
    }
    Value::Object(m)
}

pub fn mounts_json(c: &Container) -> Value {
    Value::Array(
        c.spec
            .mounts
            .iter()
            .map(|m| {
                let mut o = json!({
                    "Type": m.kind,
                    "Source": if m.kind == "tmpfs" { String::new() } else { m.source.clone() },
                    "Destination": m.destination,
                    "Mode": if m.kind == "bind" { m.options.iter().filter(|o| *o == "z" || *o == "Z").cloned().collect::<Vec<_>>().join(",") } else { "z".into() },
                    "RW": !m.readonly,
                    "Propagation": if m.kind == "bind" { "rprivate" } else { "" },
                });
                if m.kind == "volume" {
                    o["Name"] = json!(m.name);
                    o["Driver"] = json!("local");
                }
                o
            })
            .collect(),
    )
}

pub fn networks_json(c: &Container) -> Map<String, Value> {
    let mut out = Map::new();
    let eps = c.endpoints();
    let atts = c.attachments();
    let names: Vec<String> = if atts.is_empty() { vec![c.spec.network.clone()] } else { atts.iter().map(|a| a.name.clone()).collect() };
    for name in names {
        if let Ok(n) = network::find(&name) {
            let ep = eps.iter().find(|e| e.network == n.name);
            let att = atts.iter().find(|a| a.name == n.name);
            out.insert(n.name.clone(), endpoint_json(c, &n, ep, att));
        }
    }
    out
}

pub fn endpoint_json(c: &Container, n: &Network, ep: Option<&EndpointState>, att: Option<&NetAttach>) -> Value {
    let e = ep.cloned().unwrap_or_default();
    let aliases: Vec<String> = att.map(|a| a.aliases.clone()).unwrap_or_default();
    let dns_names: Vec<String> = std::iter::once(c.name.clone()).chain(aliases.iter().cloned()).chain(std::iter::once(c.id[..12].to_string())).collect();
    let ipam = att.filter(|a| !a.ipv4.is_empty() || !a.ipv6.is_empty()).map(|a| json!({"IPv4Address": a.ipv4, "IPv6Address": a.ipv6})).unwrap_or(Value::Null);
    json!({
        "IPAMConfig": ipam,
        "Links": null,
        "Aliases": if n.is_user_defined() && !aliases.is_empty() { json!(aliases) } else { Value::Null },
        "MacAddress": e.mac,
        "DriverOpts": null,
        "GwPriority": 0,
        "NetworkID": n.id,
        "EndpointID": if ep.is_some() { util::random_id_stable(&c.id, &n.id) } else { String::new() },
        "Gateway": e.gateway,
        "IPAddress": e.ip,
        "IPPrefixLen": e.prefix_len,
        "IPv6Gateway": e.gateway6,
        "GlobalIPv6Address": e.ipv6,
        "GlobalIPv6PrefixLen": e.prefix6,
        "DNSNames": if n.is_user_defined() { json!(dns_names) } else { Value::Null },
    })
}

pub fn container(c: &Container) -> Value {
    let (path, args) = c.path_and_args();
    let st = &c.state;
    let running = c.running();
    let status = if running && st.paused { "paused".to_string() } else { st.status.clone() };
    let networks = networks_json(c);
    let stored_image = crate::image::load(&c.spec.image_id).ok();
    let default_net = c.spec.network == network::DEFAULT_NETWORK;
    let primary = c.endpoints().into_iter().find(|e| e.network == network::DEFAULT_NETWORK).unwrap_or_default();
    let restart = json!({"Name": c.spec.restart_policy, "MaximumRetryCount": c.spec.restart_max});
    let mut v = json!({
        "Id": c.id,
        "Created": util::rfc3339(c.created),
        "Path": path,
        "Args": args,
        "State": {
            "Status": status,
            "Running": running,
            "Paused": running && st.paused,
            "Restarting": st.status == "restarting",
            "OOMKilled": st.oom_killed,
            "Dead": false,
            "Pid": if running { st.pid } else { 0 },
            "ExitCode": st.exit_code,
            "Error": st.error,
            "StartedAt": util::rfc3339(st.started_at),
            "FinishedAt": util::rfc3339(st.finished_at),
        },
        "Image": stored_image.as_ref().map(|i| i.display_id().to_string()).unwrap_or_else(|| c.spec.image_id.clone()),
        "ResolvConfPath": c.dir().join("resolv.conf"),
        "HostnamePath": c.dir().join("hostname"),
        "HostsPath": c.dir().join("hosts"),
        "LogPath": c.log_path(),
        "Name": format!("/{}", c.name),
        "RestartCount": st.restart_count,
        "Driver": "overlayfs",
        "Platform": "linux",
        "MountLabel": "",
        "ProcessLabel": "",
        "AppArmorProfile": "",
        "ExecIDs": null,
        "HostConfig": {
            "Binds": c.spec.mounts.iter().filter(|m| m.kind == "bind" || (m.kind == "volume" && !m.options.iter().any(|o| o == "anonymous"))).map(|m| {
                let src = if m.kind == "volume" { m.name.clone() } else { m.source.clone() };
                if m.readonly { format!("{}:{}:ro", src, m.destination) } else { format!("{}:{}", src, m.destination) }
            }).collect::<Vec<_>>(),
            "ContainerIDFile": "",
            "LogConfig": {"Type": c.spec.log_driver, "Config": c.spec.log_opts},
            "NetworkMode": if c.spec.network == network::DEFAULT_NETWORK { "bridge".to_string() } else { c.spec.network.clone() },
            "PortBindings": port_bindings(c),
            "RestartPolicy": restart,
            "AutoRemove": c.spec.auto_remove,
            "VolumeDriver": "",
            "VolumesFrom": if c.spec.volumes_from.is_empty() { Value::Null } else { json!(c.spec.volumes_from) },
            "CapAdd": c.spec.cap_add,
            "CapDrop": c.spec.cap_drop,
            "CgroupnsMode": if c.spec.cgroupns_mode.is_empty() { "private" } else { &c.spec.cgroupns_mode },
            "Dns": c.spec.dns,
            "DnsOptions": c.spec.dns_options,
            "DnsSearch": c.spec.dns_search,
            "ExtraHosts": c.spec.extra_hosts,
            "GroupAdd": c.spec.group_add,
            "IpcMode": if c.spec.ipc_mode.is_empty() { "private" } else { &c.spec.ipc_mode },
            "Cgroup": "",
            "Links": if c.spec.links.is_empty() { Value::Null } else { json!(c.spec.links.iter().map(|l| { let (n, a) = l.split_once(':').unwrap_or((l, l)); format!("/{}:/{}/{}", n, c.name, a) }).collect::<Vec<_>>()) },
            "OomScoreAdj": c.spec.oom_score_adj,
            "OomKillDisable": c.spec.oom_kill_disable,
            "PidMode": c.spec.pid_mode,
            "Privileged": c.spec.privileged,
            "PublishAllPorts": c.spec.publish_all,
            "ReadonlyRootfs": c.spec.read_only,
            "SecurityOpt": c.spec.security_opt,
            "UTSMode": c.spec.uts_mode,
            "UsernsMode": "",
            "ShmSize": if c.spec.shm_size > 0 { c.spec.shm_size } else { 67108864 },
            "Runtime": "fast-docker",
            "Isolation": "",
            "CpuShares": c.spec.cpu_shares,
            "Memory": c.spec.memory,
            "NanoCpus": c.spec.nano_cpus,
            "CgroupParent": c.spec.cgroup_parent,
            "BlkioWeight": c.spec.blkio_weight,
            "BlkioWeightDevice": c.spec.blkio_weight_device,
            "BlkioDeviceReadBps": c.spec.blkio_read_bps,
            "BlkioDeviceWriteBps": c.spec.blkio_write_bps,
            "BlkioDeviceReadIOps": c.spec.blkio_read_iops,
            "BlkioDeviceWriteIOps": c.spec.blkio_write_iops,
            "ConsoleSize": c.spec.console_size,
            "CpuCount": 0,
            "CpuPercent": 0,
            "CpuRealtimePeriod": 0,
            "CpuRealtimeRuntime": 0,
            "DeviceCgroupRules": if c.spec.device_cgroup_rules.is_empty() { Value::Null } else { json!(c.spec.device_cgroup_rules) },
            "DeviceRequests": if c.spec.device_requests.is_empty() { Value::Null } else { json!(c.spec.device_requests) },
            "IOMaximumBandwidth": 0,
            "IOMaximumIOps": 0,
            "MemorySwappiness": null,
            "CpuPeriod": c.spec.cpu_period,
            "CpuQuota": c.spec.cpu_quota,
            "CpusetCpus": c.spec.cpuset_cpus,
            "CpusetMems": c.spec.cpuset_mems,
            "Devices": c.spec.devices.iter().map(|d| {
                let mut p = d.split(':');
                let host = p.next().unwrap_or_default().to_string();
                let ctr = p.next().unwrap_or(&host).to_string();
                json!({"PathOnHost": host, "PathInContainer": ctr, "CgroupPermissions": p.next().unwrap_or("rwm")})
            }).collect::<Vec<_>>(),
            "MemoryReservation": c.spec.memory_reservation,
            "MemorySwap": c.spec.memory_swap,
            "PidsLimit": match c.spec.pids_limit { 0 => Value::Null, n if n < 0 => json!(0), n => json!(n) },
            "Ulimits": c.spec.ulimits.iter().map(|u| {
                let (n, v) = u.split_once('=').unwrap_or((u, "0"));
                let (s, h) = v.split_once(':').unwrap_or((v, v));
                json!({"Name": n, "Soft": s.parse::<i64>().unwrap_or(0), "Hard": h.parse::<i64>().unwrap_or(0)})
            }).collect::<Vec<_>>(),
            "Sysctls": c.spec.sysctls,
            "Tmpfs": c.spec.mounts.iter().filter(|m| m.kind == "tmpfs").map(|m| (m.destination.clone(), Value::String(m.options.join(",")))).collect::<Map<_, _>>(),
            "MaskedPaths": if c.spec.privileged { json!(null) } else { json!(["/proc/asound","/proc/acpi","/proc/kcore","/proc/keys","/proc/latency_stats","/proc/timer_list","/proc/timer_stats","/proc/sched_debug","/proc/scsi","/sys/firmware","/sys/devices/virtual/powercap"]) },
            "ReadonlyPaths": if c.spec.privileged { json!(null) } else { json!(["/proc/bus","/proc/fs","/proc/irq","/proc/sys","/proc/sysrq-trigger"]) },
        },
        "GraphDriver": {"Data": null, "Name": "overlayfs"},
        "Mounts": mounts_json(c),
        "Config": {
            "Hostname": c.spec.hostname,
            "Domainname": c.spec.domainname,
            "User": c.spec.user,
            "AttachStdin": c.spec.open_stdin && c.spec.stdin_once,
            "AttachStdout": true,
            "AttachStderr": true,
            "Tty": c.spec.tty,
            "OpenStdin": c.spec.open_stdin,
            "StdinOnce": c.spec.stdin_once,
            "Env": c.spec.env,
            "Cmd": if c.spec.cmd.is_empty() { Value::Null } else { json!(c.spec.cmd) },
            "Image": c.spec.image,
            "Volumes": if c.spec.mounts.iter().any(|m| m.kind == "volume") {
                Value::Object(c.spec.mounts.iter().filter(|m| m.kind == "volume").map(|m| (m.destination.clone(), json!({}))).collect())
            } else { Value::Null },
            "WorkingDir": c.spec.working_dir,
            "Entrypoint": if c.spec.entrypoint.is_empty() { Value::Null } else { json!(c.spec.entrypoint) },
            "Labels": c.spec.labels,
        },
        "NetworkSettings": {
            "SandboxID": if running { util::random_id_stable(&c.id, "sandbox") } else { String::new() },
            "SandboxKey": if running { format!("/proc/{}/ns/net", st.pid) } else { String::new() },
            "Ports": port_map(c),
            "EndpointID": if running && default_net { util::random_id_stable(&c.id, network::DEFAULT_NETWORK) } else { String::new() },
            "Gateway": primary.gateway,
            "GlobalIPv6Address": primary.ipv6,
            "GlobalIPv6PrefixLen": primary.prefix6,
            "IPAddress": primary.ip,
            "IPPrefixLen": primary.prefix_len,
            "IPv6Gateway": primary.gateway6,
            "MacAddress": primary.mac,
            "Networks": networks,
        }
    });
    if let Some(h) = crate::health::state_json(c) {
        v["State"]["Health"] = h;
    }
    if !c.spec.annotations.is_empty() {
        v["HostConfig"]["Annotations"] = json!(c.spec.annotations);
    }
    if let Some(h) = &c.spec.healthcheck {
        v["Config"]["Healthcheck"] = h.to_json();
    }
    if !c.spec.exposed_ports.is_empty() {
        v["Config"]["ExposedPorts"] = exposed(c);
    }
    if !c.spec.stop_signal.is_empty() {
        v["Config"]["StopSignal"] = json!(c.spec.stop_signal);
    }
    if let Some(t) = c.spec.stop_timeout {
        v["Config"]["StopTimeout"] = json!(t);
    }
    if c.spec.init {
        v["HostConfig"]["Init"] = json!(true);
    }
    if let Some(hc) = v["HostConfig"].as_object_mut() {
        for k in ["Sysctls", "Tmpfs"] {
            if hc.get(k).and_then(|x| x.as_object()).is_some_and(|m| m.is_empty()) {
                hc.remove(k);
            }
        }
    }
    let image = stored_image.map(|i| i.with_ref(&c.spec.image));
    if api_at_least(48) {
        if let Some(img) = &image {
            v["ImageManifestDescriptor"] = img.manifest_descriptor();
        }
    }
    if api_at_least(52) {
        if let Some(o) = v.as_object_mut() {
            o.remove("GraphDriver");
            o.insert("Storage".into(), json!({"RootFS": {"Snapshot": {"Name": "overlayfs"}}}));
        }
        if let Some(ns) = v["NetworkSettings"].as_object_mut() {
            for k in TOP_LEVEL_ENDPOINT_FIELDS {
                ns.remove(k);
            }
        }
    }
    v
}

pub fn health_summary(c: &Container) -> Value {
    if c.state.health.is_empty() {
        json!({"Status": "none", "FailingStreak": 0})
    } else {
        json!({"Status": c.state.health, "FailingStreak": c.state.health_failing})
    }
}

const OCI_IMAGE_CONFIG_FIELDS: [&str; 13] = ["User", "ExposedPorts", "Env", "Entrypoint", "Cmd", "Volumes", "WorkingDir", "Labels", "StopSignal", "ArgsEscaped", "Healthcheck", "OnBuild", "Shell"];

pub fn typed_view(v: &Value) -> Value {
    let mut out = v.clone();
    if out.get("RootFS").is_some() {
        if let Some(cfg) = out.get_mut("Config").and_then(|c| c.as_object_mut()) {
            for k in OCI_IMAGE_CONFIG_FIELDS {
                cfg.entry(k).or_insert(Value::Null);
            }
        }
    }
    out
}

fn image_config_oci(cfg: &Value) -> Value {
    let mut out = Map::new();
    for k in OCI_IMAGE_CONFIG_FIELDS {
        match cfg.get(k) {
            None | Some(Value::Null) => {}
            Some(Value::String(x)) if x.is_empty() => {}
            Some(Value::Array(x)) if x.is_empty() => {}
            Some(Value::Object(x)) if x.is_empty() => {}
            Some(Value::Bool(false)) => {}
            Some(x) => {
                out.insert(k.to_string(), x.clone());
            }
        }
    }
    Value::Object(out)
}

pub fn add_size(c: &Container, v: &mut Value) {
    let rw = crate::transfer::rw_disk_usage(&c.upper());
    let img = crate::image::load(&c.spec.image_id).map(|i| i.meta.size).unwrap_or(0);
    v["SizeRw"] = json!(rw);
    v["SizeRootFs"] = json!(rw + img);
}

fn image_config<T: serde::Serialize>(c: &T) -> Value {
    let mut out = json!({
        "Hostname": "", "Domainname": "", "User": "", "AttachStdin": false, "AttachStdout": false, "AttachStderr": false,
        "Tty": false, "OpenStdin": false, "StdinOnce": false, "Env": null, "Cmd": null, "Image": "", "Volumes": null,
        "WorkingDir": "", "Entrypoint": null, "OnBuild": null, "Labels": null,
    });
    if let Some(m) = serde_json::to_value(c).ok().as_ref().and_then(|v| v.as_object()) {
        for (k, v) in m {
            out[k] = v.clone();
        }
    }
    out
}

pub fn image(img: &Image) -> Value {
    let cfg = &img.config;
    let size = img.meta.size;
    let mut v = json!({
        "Id": img.display_id(),
        "RepoTags": img.tags,
        "RepoDigests": img.meta.repo_digests,
        "Parent": img.meta.parent,
        "Comment": cfg.history.last().and_then(|h| h.comment.clone()).unwrap_or_default(),
        "Created": cfg.created.clone().unwrap_or_else(|| util::rfc3339(0)),
        "DockerVersion": "",
        "Author": cfg.author.clone().unwrap_or_default(),
        "Config": image_config(&cfg.config),
        "Architecture": cfg.architecture,
        "Variant": cfg.variant,
        "Os": cfg.os,
        "Size": size,
        "GraphDriver": {"Data": null, "Name": "overlayfs"},
        "RootFS": {"Type": "layers", "Layers": cfg.rootfs.diff_ids},
        "Metadata": {"LastTagTime": "0001-01-01T00:00:00Z"}
    });
    if api_at_least(48) {
        v["Descriptor"] = img.descriptor();
    }
    if api_at_least(50) {
        v["Config"] = image_config_oci(&v["Config"]);
    }
    if api_at_least(52) {
        if let Some(o) = v.as_object_mut() {
            o.remove("GraphDriver");
            o.remove("DockerVersion");
            for k in ["Author", "Parent"] {
                if o.get(k).and_then(|a| a.as_str()).is_some_and(str::is_empty) {
                    o.remove(k);
                }
            }
        }
    }
    if api_at_least(53) && !img.meta.repo_digests.is_empty() {
        let repos: Vec<Value> = img
            .meta
            .repo_digests
            .iter()
            .filter_map(|d| d.split_once('@'))
            .filter_map(|(name, _)| crate::reference::Reference::parse(name).ok())
            .map(|r| json!({"Repository": r.full_name()}))
            .collect();
        v["Identity"] = json!({"Pull": repos});
    }
    v
}

pub fn network(n: &Network) -> anyhow::Result<Value> {
    let mut containers = Map::new();
    // endpoints() is empty unless the container is running.
    for c in crate::container::list_live()? {
        for e in c.endpoints().into_iter().filter(|e| e.network == n.name) {
            containers.insert(c.id.clone(), json!({
                "Name": c.name,
                "EndpointID": util::random_id_stable(&c.id, &n.id),
                "MacAddress": e.mac,
                "IPv4Address": format!("{}/{}", e.ip, e.prefix_len),
                "IPv6Address": if e.ipv6.is_empty() { String::new() } else { format!("{}/{}", e.ipv6, e.prefix6) },
            }));
        }
    }
    let mut ipam_config: Vec<(bool, Value)> = Vec::new();
    if !n.subnet.is_empty() {
        ipam_config.push((n.subnet_auto, json!({"Subnet": n.subnet, "Gateway": n.gateway})));
    }
    if n.ipv6 {
        ipam_config.push((n.subnet6_auto, json!({"Subnet": n.subnet6, "Gateway": n.gateway6})));
    }
    ipam_config.sort_by_key(|(auto, _)| *auto);
    let ipam_config: Vec<Value> = ipam_config.into_iter().map(|(_, v)| v).collect();
    let mut options = json!(n.options);
    if n.name == network::DEFAULT_NETWORK {
        options["com.docker.network.bridge.name"] = json!(n.bridge);
    }
    let mut v = json!({
        "Name": n.name,
        "Id": n.id,
        "Created": util::rfc3339(n.created),
        "Scope": n.scope(),
        "Driver": n.driver,
        "EnableIPv4": true,
        "EnableIPv6": n.ipv6,
        "IPAM": {"Driver": if n.ipam_driver.is_empty() { "default".to_string() } else { n.ipam_driver.clone() }, "Options": {}, "Config": ipam_config},
        "Internal": n.internal,
        "Attachable": n.attachable,
        "Ingress": n.ingress,
        "ConfigFrom": {"Network": ""},
        "ConfigOnly": false,
        "Containers": containers,
        "Options": options,
        "Labels": n.labels,
    });
    if api_at_least(52) && !n.subnet.is_empty() {
        let (_, len) = n.prefix();
        let in_use = 3 + network::leases_of(n)?.len() as u64;
        let total = 1u64 << (32 - u32::from(len.min(32)));
        v["Status"] = json!({"IPAM": {"Subnets": {n.subnet.clone(): {"IPsInUse": in_use, "DynamicIPsAvailable": total.saturating_sub(in_use)}}}});
    }
    Ok(v)
}

pub fn volume(v: &crate::ops::VolumeMeta) -> Value {
    json!({
        "CreatedAt": util::rfc3339(v.created),
        "Driver": v.driver,
        "Labels": if v.labels.is_empty() { Value::Null } else { json!(v.labels) },
        "Mountpoint": crate::ops::volume_mountpoint(v),
        "Options": if v.opts.is_empty() { Value::Null } else { json!(v.opts) },
        "Name": v.name,
        "Scope": "local",
    })
}

#[cfg(test)]
#[path = "bug_pbt/inspect_g3.rs"]
mod bug_pbt_g3;

#[cfg(test)]
#[path = "bug_pbt/inspect_net.rs"]
mod bug_pbt_net;
