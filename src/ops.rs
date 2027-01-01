use crate::cgroup;
use crate::container::{self, Container, Mount, PortBinding, Spec};
use crate::errdefs::invalid_parameter;
use crate::image::{self, PullOutput};
use crate::network;
use crate::shim;
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Default, Clone)]
pub struct CreateOpts {
    pub name: Option<String>,
    pub spec: Spec,
    pub cmd: Option<Vec<String>>,
    pub entrypoint: Option<Vec<String>>,
    pub env: Vec<String>,
    pub volumes: Vec<String>,
    pub mounts: Vec<String>,
    pub tmpfs: Vec<String>,
    pub publish: Vec<String>,
    pub expose: Vec<String>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    pub pull: String,
    pub platform: Option<String>,
    /// Requested OCI runtime; only validated, fast-docker always runs containers itself.
    pub runtime: String,
    /// `OomKillDisable` / `MemorySwappiness` as requested. Neither is supported
    /// on cgroup v2: both are discarded with a warning, like Docker does.
    pub oom_kill_disable: Option<bool>,
    pub memory_swappiness: Option<i64>,
}

impl CreateOpts {
    /// A request for `image` with nothing else set; the image is not pulled.
    pub fn for_image(image: &str) -> CreateOpts {
        CreateOpts { spec: Spec { image: image.to_string(), ..Default::default() }, pull: "never".into(), ..Default::default() }
    }
}

/// Warnings for a create request, returned by the API and printed by the CLI.
pub fn create_warnings(opts: &CreateOpts) -> Vec<&'static str> {
    let mut w = Vec::new();
    if opts.memory_swappiness.is_some_and(|v| v >= 0) {
        w.push("Your kernel does not support memory swappiness capabilities or the cgroup is not mounted. Memory swappiness discarded.");
    }
    if opts.oom_kill_disable == Some(true) {
        w.push("Your kernel does not support OomKillDisable. OomKillDisable discarded.");
    }
    if !opts.spec.links.is_empty() && matches!(opts.spec.network.as_str(), "" | "default" | network::DEFAULT_NETWORK) {
        w.push("Links on the default bridge network are deprecated and will be removed in a future release. Use a custom network instead.");
    }
    w
}

pub const RESTART_POLICIES: [&str; 4] = ["no", "always", "unless-stopped", "on-failure"];

/// The daemon-side checks of a create request, applied to `fast-docker create/run`
/// and `POST /containers/create` alike (moby's `verifyContainerSettings`).
/// Every failure is an invalid parameter (HTTP 400).
pub fn validate_create(opts: &CreateOpts) -> Result<()> {
    let s = &opts.spec;
    let driver = if s.log_driver.is_empty() { "json-file" } else { s.log_driver.as_str() };
    crate::logdrivers::validate(driver, &s.log_opts).map_err(|e| invalid_parameter(format!("{:#}", e)))?;
    if let Some(w) = opts.workdir.as_deref().filter(|w| !w.is_empty() && !w.starts_with('/')) {
        return Err(invalid_parameter(format!("the working directory '{}' is invalid, it needs to be an absolute path", w)));
    }
    if !matches!(opts.runtime.as_str(), "" | "runc" | "io.containerd.runc.v2" | "fast-docker") {
        return Err(invalid_parameter(format!("unknown or invalid runtime name: {}", opts.runtime)));
    }
    if !s.mac_address.is_empty() && network::parse_mac(&s.mac_address).is_none() {
        return Err(invalid_parameter(format!("{} is not a valid mac address", s.mac_address)));
    }
    if (!opts.publish.is_empty() || s.publish_all) && s.network.starts_with("container:") {
        return Err(invalid_parameter("conflicting options: port publishing and the container type network mode"));
    }
    let policy = if s.restart_policy.is_empty() { "no" } else { s.restart_policy.as_str() };
    if !RESTART_POLICIES.contains(&policy) {
        return Err(invalid_parameter(format!("invalid restart policy: unknown policy '{}'; use one of 'no', 'always', 'on-failure', or 'unless-stopped'", policy)));
    }
    if s.auto_remove && policy != "no" {
        return Err(invalid_parameter("conflicting options: cannot specify both --restart and --rm"));
    }
    if !s.cpuset_mems.is_empty() && !util::valid_cpu_list(&s.cpuset_mems) {
        return Err(invalid_parameter(format!("Invalid value {} for cpuset mems", s.cpuset_mems)));
    }
    if !s.cpuset_mems.is_empty() {
        let available = cgroup::available_mems();
        let have = util::parse_cpu_list(&available);
        if util::parse_cpu_list(&s.cpuset_mems).iter().any(|n| !have.contains(n)) {
            return Err(invalid_parameter(format!("Requested memory nodes are not available - requested {}, available: {}", s.cpuset_mems, available)));
        }
    }
    if s.blkio_weight != 0 && !(10..=1000).contains(&s.blkio_weight) {
        return Err(invalid_parameter("Range of blkio weight is from 10 to 1000"));
    }
    Ok(())
}

pub fn ensure_image(name: &str, pull: &str, platform: Option<&str>, err: &mut dyn Write) -> Result<String> {
    if pull != "always" {
        if let Some(id) = image::resolve_platform(name, platform)? {
            return Ok(id);
        }
        if pull == "never" {
            let shown = crate::reference::Reference::parse(name).map(|r| r.familiar_string()).unwrap_or_else(|_| name.to_string());
            bail!("No such image: {}", shown);
        }
        let r = crate::reference::Reference::parse(name)?;
        writeln!(err, "Unable to find image '{}' locally", r.familiar_string())?;
    }
    let prev = image::resolve(name)?;
    let mut out = PullOutput { out: err, quiet: false };
    let id = image::pull(name, platform, &mut out)?;
    if let (Some(prev), Some(_)) = (prev, platform) {
        if prev != id {
            let prev_cfg = image::load(&prev)?.config;
            let new_cfg = image::load(&id)?.config;
            if image::platform_string(&prev_cfg) != image::platform_string(&new_cfg) {
                let mut v = image::variants(name);
                v.insert(image::platform_string(&prev_cfg), prev.clone());
                v.insert(image::platform_string(&new_cfg), id.clone());
                let host = image::host_platform();
                let host = format!("linux/{}{}", host.0, host.1.map(|v| format!("/{}", v)).unwrap_or_default());
                let default = v.values().find(|i| image::load(i).map(|img| image::platform_matches(&img.config, &host)).unwrap_or(false)).cloned().unwrap_or(prev);
                image::set_variants(name, &default, v)?;
            }
        }
    }
    Ok(id)
}

fn merge_env(base: &[String], overrides: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for o in overrides {
        let entry = match o.split_once('=') {
            Some(_) => o.clone(),
            None => match crate::vmguest::client_var(o) {
                Some(v) => format!("{}={}", o, v),
                None => continue,
            },
        };
        let key = entry.split('=').next().unwrap_or_default().to_string();
        match out.iter().position(|e| e.split('=').next() == Some(key.as_str())) {
            Some(pos) => out[pos] = entry,
            None => out.push(entry),
        }
    }
    for b in base {
        let key = b.split('=').next().unwrap_or_default();
        if !out.iter().any(|e| e.split('=').next() == Some(key)) {
            out.push(b.clone());
        }
    }
    out
}

pub fn parse_volume(spec: &str) -> Result<Mount> {
    let parts: Vec<&str> = spec.split(':').collect();
    let (src, dst, opts) = match parts.len() {
        1 => ("", parts[0], ""),
        2 if parts[1].starts_with('/') => (parts[0], parts[1], ""),
        2 => ("", parts[0], parts[1]),
        3 => (parts[0], parts[1], parts[2]),
        _ => bail!("invalid volume specification: '{}'", spec),
    };
    if !dst.starts_with('/') {
        bail!("invalid volume specification: '{}': invalid mount config: mount path must be absolute", spec);
    }
    let options: Vec<String> = opts.split(',').filter(|s| !s.is_empty()).map(String::from).collect();
    let readonly = options.iter().any(|o| o == "ro");
    if src.is_empty() {
        return Ok(Mount {
            kind: "volume".into(),
            name: util::random_id(),
            destination: dst.into(),
            readonly,
            options: {
                let mut o = options;
                o.push("anonymous".into());
                o
            },
            ..Default::default()
        });
    }
    if src.starts_with('/') || src.starts_with('.') || src.starts_with('~') {
        let p = if let Some(rest) = src.strip_prefix('~') {
            format!("{}{}", crate::vmguest::client_var("HOME").unwrap_or_default(), rest)
        } else {
            src.to_string()
        };
        let abs = crate::vmguest::bind_source(std::path::absolute(&p).unwrap_or_else(|_| PathBuf::from(&p)))?;
        if !abs.exists() {
            fs::create_dir_all(&abs).with_context(|| format!("create bind source {}", abs.display()))?;
        }
        return Ok(Mount {
            kind: "bind".into(),
            source: abs.to_string_lossy().to_string(),
            destination: dst.into(),
            readonly,
            options,
            ..Default::default()
        });
    }
    Ok(Mount {
        kind: "volume".into(),
        name: src.into(),
        source: crate::runtime::volume_dir(src).to_string_lossy().to_string(),
        destination: dst.into(),
        readonly,
        options,
    })
}

pub fn parse_mount(spec: &str) -> Result<Mount> {
    let mut m = Mount { kind: "volume".into(), ..Default::default() };
    for kv in spec.split(',') {
        let (k, v) = kv.split_once('=').unwrap_or((kv, "true"));
        match k {
            "type" => m.kind = v.into(),
            "source" | "src" => m.source = v.into(),
            "target" | "destination" | "dst" => m.destination = v.into(),
            "readonly" | "ro" => m.readonly = v != "false" && v != "0",
            "tmpfs-size" => m.options.push(format!("size={}", v)),
            "tmpfs-mode" => m.options.push(format!("mode={}", v)),
            "volume-nocopy" => m.options.push("nocopy".into()),
            "volume-driver" => m.options.push(format!("driver={}", v)),
            "volume-opt" => m.options.push(format!("opt:{}", v)),
            "bind-propagation" | "consistency" | "volume-label" => {}
            _ => bail!("unexpected key '{}' in '{}'", k, spec),
        }
    }
    if !matches!(m.kind.as_str(), "bind" | "volume" | "tmpfs") {
        bail!("invalid mount config for type \"{}\": mount type unknown", m.kind);
    }
    if m.destination.is_empty() {
        bail!("invalid mount config for type \"{}\": field Target must not be empty", m.kind);
    }
    match m.kind.as_str() {
        "bind" => {
            if m.source.is_empty() {
                bail!("invalid mount config for type \"bind\": field Source must not be empty");
            }
            m.source = crate::vmguest::bind_source(PathBuf::from(&m.source))?.to_string_lossy().into_owned();
            if !std::path::Path::new(&m.source).exists() {
                bail!("invalid mount config for type \"bind\": bind source path does not exist: {}", m.source);
            }
        }
        "volume" => {
            if m.source.is_empty() {
                m.name = util::random_id();
                m.options.push("anonymous".into());
            } else {
                m.name = m.source.clone();
            }
            m.source = crate::runtime::volume_dir(&m.name).to_string_lossy().to_string();
        }
        _ => {}
    }
    Ok(m)
}

pub fn parse_tmpfs(spec: &str) -> Mount {
    let (dst, opts) = spec.split_once(':').unwrap_or((spec, ""));
    Mount {
        kind: "tmpfs".into(),
        destination: dst.into(),
        options: opts.split(',').filter(|s| !s.is_empty()).map(String::from).collect(),
        readonly: opts.split(',').any(|o| o == "ro"),
        ..Default::default()
    }
}

/// The container's (entrypoint, cmd) from the image defaults and the request.
/// An entrypoint override (`[""]` resets it) drops the image's cmd.
pub(crate) fn resolve_command(image_ep: Option<&Vec<String>>, image_cmd: Option<&Vec<String>>, entrypoint: Option<Vec<String>>, cmd: Option<Vec<String>>) -> Result<(Vec<String>, Vec<String>)> {
    let entrypoint_overridden = entrypoint.is_some();
    let entrypoint = match entrypoint {
        Some(e) if e.len() == 1 && e[0].is_empty() => vec![],
        Some(e) => e,
        None => image_ep.cloned().unwrap_or_default(),
    };
    let cmd = match cmd {
        Some(c) if !c.is_empty() => c,
        _ if entrypoint_overridden => vec![],
        _ => image_cmd.cloned().unwrap_or_default(),
    };
    if entrypoint.is_empty() && cmd.is_empty() {
        return Err(crate::errdefs::invalid_parameter("no command specified"));
    }
    Ok((entrypoint, cmd))
}

pub fn create(opts: CreateOpts, err: &mut dyn Write) -> Result<Container> {
    validate_create(&opts)?;
    let image_id = ensure_image(&opts.spec.image, &opts.pull, opts.platform.as_deref(), err)?;
    let img = image::load(&image_id)?;
    let ic = &img.config.config;
    let id = util::random_id();
    let name = match &opts.name {
        Some(n) => {
            let n = n.trim_start_matches('/').to_string();
            container::validate_name(&n)?;
            n
        }
        None => container::generate_name(),
    };
    let _lock = util::lock_file(&container::containers_root().join(".names.lock"))?;
    if let Some(other) = container::name_holder(&name)? {
        bail!(
            "Conflict. The container name \"/{}\" is already in use by container \"{}\". You have to remove (or rename) that container to be able to reuse that name.",
            name,
            other.id
        );
    }
    let mut spec = opts.spec.clone();
    spec.image_id = image_id.clone();
    spec.oom_kill_disable = opts.oom_kill_disable.map(|_| false);
    (spec.entrypoint, spec.cmd) = resolve_command(ic.entrypoint.as_ref(), ic.cmd.as_ref(), opts.entrypoint, opts.cmd)?;
    spec.env = merge_env(&ic.env.clone().unwrap_or_default(), &opts.env);
    spec.working_dir = opts.workdir.unwrap_or_else(|| ic.working_dir.clone());
    spec.user = opts.user.unwrap_or_else(|| ic.user.clone());
    let mut labels: BTreeMap<String, String> = ic.labels.clone().unwrap_or_default();
    labels.extend(spec.labels.clone());
    spec.labels = labels;
    let mut exposed: Vec<String> = ic.exposed_ports.as_ref().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    for e in &opts.expose {
        let e = if e.contains('/') { e.clone() } else { format!("{}/tcp", e) };
        if !exposed.contains(&e) {
            exposed.push(e);
        }
    }
    let mut ports: Vec<PortBinding> = Vec::new();
    for p in &opts.publish {
        for b in network::parse_publish(p).map_err(|e| invalid_parameter(format!("{:#}", e)))? {
            let key = format!("{}/{}", b.container_port, b.proto);
            if !exposed.contains(&key) {
                exposed.push(key);
            }
            ports.push(b);
        }
    }
    if spec.publish_all {
        for e in &exposed {
            let (port, proto) = e.split_once('/').unwrap_or((e, "tcp"));
            let port: u16 = port.parse().unwrap_or(0);
            if !ports.iter().any(|p| p.container_port == port && p.proto == proto) {
                ports.push(PortBinding { host_ip: String::new(), host_port: 0, container_port: port, proto: proto.into(), ipv6: false });
            }
        }
    }
    ports.extend(spec.ports.iter().cloned());
    spec.ports = ports;
    exposed.sort();
    spec.exposed_ports = exposed;
    if spec.stop_signal.is_empty() {
        spec.stop_signal = ic.stop_signal.clone().unwrap_or_default();
    }
    let image_health = ic.healthcheck.as_ref().and_then(crate::health::HealthConfig::from_json);
    spec.healthcheck = match &spec.healthcheck {
        Some(o) => Some(o.merged_over(image_health.as_ref())),
        None => image_health,
    };
    if spec.hostname.is_empty() {
        spec.hostname = if spec.network == "host" {
            fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_string()
        } else {
            id[..12].to_string()
        };
    }
    if spec.network.is_empty() {
        spec.network = network::DEFAULT_NETWORK.into();
    }
    if !matches!(spec.network.as_str(), "host" | "none") && !spec.network.starts_with("container:") {
        network::find(&spec.network)?;
    }
    for e in &spec.extra_networks {
        network::find(&e.name)?;
    }
    let mut mounts: Vec<Mount> = spec.mounts.clone();
    for vf in &spec.volumes_from {
        let (src, mode) = vf.split_once(':').unwrap_or((vf, ""));
        let other = container::find(src)?;
        for m in &other.spec.mounts {
            if m.kind == "tmpfs" {
                continue;
            }
            let mut m = m.clone();
            match mode {
                "ro" => m.readonly = true,
                "rw" => m.readonly = false,
                _ => {}
            }
            m.options.retain(|o| o != "anonymous");
            mounts.push(m);
        }
    }
    for l in &spec.links {
        let name = l.split(':').next().unwrap_or(l);
        container::find(name).map_err(|_| anyhow!("could not get container for {}", name))?;
    }
    for v in &opts.volumes {
        mounts.push(parse_volume(v)?);
    }
    for m in &opts.mounts {
        mounts.push(parse_mount(m)?);
    }
    for t in &opts.tmpfs {
        mounts.push(parse_tmpfs(t));
    }
    if let Some(vols) = &ic.volumes {
        for path in vols.keys() {
            if !mounts.iter().any(|m| &m.destination == path) {
                mounts.push(Mount {
                    kind: "volume".into(),
                    name: util::random_id(),
                    destination: path.clone(),
                    options: vec!["anonymous".into()],
                    ..Default::default()
                });
            }
        }
    }
    for m in mounts.iter_mut() {
        if m.kind == "volume" {
            m.source = crate::runtime::volume_dir(&m.name).to_string_lossy().to_string();
            let driver = m.options.iter().find_map(|o| o.strip_prefix("driver=").map(String::from)).unwrap_or_else(|| spec.volume_driver.clone());
            let opts: BTreeMap<String, String> = m.options.iter().filter_map(|o| o.strip_prefix("opt:")).filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
            let v = create_volume(&m.name, &driver, opts, BTreeMap::new(), m.options.iter().any(|o| o == "anonymous"))?;
            if v.driver != "local" {
                m.source.clear();
            }
        }
    }
    spec.mounts = mounts;
    if spec.log_driver.is_empty() {
        spec.log_driver = "json-file".into();
    }
    if spec.restart_policy.is_empty() {
        spec.restart_policy = "no".into();
    }
    let mut c = Container { id, name, created: util::now_nanos(), spec, ..Default::default() };
    c.create()?;
    c.update_state(|s| s.status = "created".into())?;
    crate::events::container("create", &c, &[]);
    c.state.status = "created".into();
    Ok(c)
}

pub fn start_detached(c: &Container) -> Result<i32> {
    start_with_clients(c, 0)
}

pub fn start_with_clients(c: &Container, wait_clients: usize) -> Result<i32> {
    let r = start_full(c, wait_clients, None);
    if r.is_err() && c.spec.auto_remove {
        let _ = remove(c, true, true);
    }
    r
}

pub fn start_from_checkpoint(c: &Container, name: &str, dir: Option<&str>) -> Result<i32> {
    crate::checkpoint::criu_available()?;
    let p = crate::checkpoint::path(c, name, dir)?;
    crate::checkpoint::load(&p)?;
    start_full(c, 0, Some(&p))
}

fn start_full(c: &Container, wait_clients: usize, restore: Option<&std::path::Path>) -> Result<i32> {
    let c = c.current()?;
    if c.running() {
        return Ok(c.state.pid);
    }
    let mut h = shim::spawn(&c.id, None, wait_clients, restore)?;
    match h.wait_started() {
        shim::Started::Ok(pid) => Ok(pid),
        shim::Started::Err(code, msg) => Err(crate::runtime::start_error(code, &msg)),
    }
}

fn wait_until(deadline: Duration, mut f: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    let mut sleep = 1u64;
    while start.elapsed() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(sleep));
        sleep = (sleep * 2).min(50);
    }
    f()
}

pub fn wait_stopped(id: &str, timeout: Duration) -> Result<Option<Container>> {
    let mut last = None;
    let mut error = None;
    let ok = wait_until(timeout, || match Container::load(id) {
        Ok(c) => {
            let done = c.state.status != "running" && c.state.status != "restarting";
            last = Some(c);
            done
        }
        Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) => {
            last = None;
            true
        }
        Err(e) => {
            error = Some(e);
            true
        }
    });
    if let Some(error) = error {
        return Err(error);
    }
    if ok {
        Ok(last)
    } else {
        Ok(None)
    }
}

pub fn signal_number(s: &str) -> Result<i32> {
    let u = s.trim().to_ascii_uppercase();
    let u = u.strip_prefix("SIG").unwrap_or(&u);
    if let Ok(n) = u.parse::<i32>() {
        return Ok(n);
    }
    Ok(match u {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "ILL" => libc::SIGILL,
        "TRAP" => libc::SIGTRAP,
        "ABRT" | "IOT" => libc::SIGABRT,
        "BUS" => libc::SIGBUS,
        "FPE" => libc::SIGFPE,
        "KILL" => libc::SIGKILL,
        "USR1" => libc::SIGUSR1,
        "SEGV" => libc::SIGSEGV,
        "USR2" => libc::SIGUSR2,
        "PIPE" => libc::SIGPIPE,
        "ALRM" => libc::SIGALRM,
        "TERM" => libc::SIGTERM,
        "CHLD" => libc::SIGCHLD,
        "CONT" => libc::SIGCONT,
        "STOP" => libc::SIGSTOP,
        "TSTP" => libc::SIGTSTP,
        "TTIN" => libc::SIGTTIN,
        "TTOU" => libc::SIGTTOU,
        "URG" => libc::SIGURG,
        "XCPU" => libc::SIGXCPU,
        "XFSZ" => libc::SIGXFSZ,
        "VTALRM" => libc::SIGVTALRM,
        "PROF" => libc::SIGPROF,
        "WINCH" => libc::SIGWINCH,
        "IO" | "POLL" => libc::SIGIO,
        "PWR" => libc::SIGPWR,
        "SYS" => libc::SIGSYS,
        _ => bail!("Invalid signal: {}", s),
    })
}

pub fn restart(c: &Container, timeout: Option<i64>, signal: Option<&str>) -> Result<()> {
    stop(c, timeout, signal)?;
    let c = c.current()?;
    start_detached(&c)?;
    crate::events::container("restart", &c, &[]);
    Ok(())
}

pub fn stop(c: &Container, timeout: Option<i64>, signal: Option<&str>) -> Result<()> {
    if !c.running() && c.state.status != "restarting" {
        return Ok(());
    }
    if c.state.status == "restarting" {
        c.update_state(|s| s.stopping = true)?;
        wait_stopped(&c.id, Duration::from_secs(70))?;
        return Ok(());
    }
    c.update_state(|s| {
        s.stopping = true;
        s.stop_requested = true;
    })?;
    let sig_name = signal
        .map(String::from)
        .or_else(|| Some(c.spec.stop_signal.clone()).filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "SIGTERM".into());
    let sig = signal_number(&sig_name)?;
    let t = timeout.or(c.spec.stop_timeout).unwrap_or(10);
    if c.state.paused {
        let _ = cgroup::freeze(&c.id, false);
    }
    unsafe { libc::kill(c.state.pid, sig) };
    crate::events::container("kill", c, &[("signal", &sig.to_string())]);
    let gone = t < 0 || wait_until(Duration::from_secs(t.max(0) as u64), || !c.is_alive());
    if !gone || (t >= 0 && c.is_alive()) {
        unsafe { libc::kill(c.state.pid, libc::SIGKILL) };
        crate::events::container("kill", c, &[("signal", &libc::SIGKILL.to_string())]);
    }
    let stopped = wait_stopped(&c.id, Duration::from_secs(10))?.ok_or_else(|| anyhow!("timed out waiting for container {} to stop", c.id))?;
    crate::events::container("stop", c, &[]);
    crate::events::container("die", c, &[("exitCode", &stopped.state.exit_code.to_string())]);
    Ok(())
}

#[derive(Default)]
pub struct Update {
    pub memory: Option<i64>,
    pub memory_swap: Option<i64>,
    pub memory_reservation: Option<i64>,
    pub nano_cpus: Option<i64>,
    pub cpu_shares: Option<i64>,
    pub cpu_quota: Option<i64>,
    pub cpu_period: Option<i64>,
    pub cpuset_cpus: Option<String>,
    pub pids_limit: Option<i64>,
    pub restart: Option<String>,
}

pub fn update(c: &Container, u: &Update) -> Result<()> {
    let cur = c.update_config(|cur| {
        update_spec(&mut cur.spec, u)?;
        if cur.running() {
            cgroup::apply(&cgroup::path_for(&cur.id), &cur.spec)?;
        }
        Ok(())
    })?;
    crate::events::container("update", &cur, &[]);
    Ok(())
}

/// The settings of a container after an update request.
pub(crate) fn update_spec(s: &mut Spec, u: &Update) -> Result<()> {
    {
        if let Some(v) = u.memory {
            s.memory = v;
        }
        if let Some(v) = u.memory_swap {
            s.memory_swap = v;
        }
        if let Some(v) = u.memory_reservation {
            s.memory_reservation = v;
        }
        if let Some(v) = u.nano_cpus {
            s.nano_cpus = v;
        }
        if let Some(v) = u.cpu_shares {
            s.cpu_shares = v;
        }
        if let Some(v) = u.cpu_quota {
            s.cpu_quota = v;
        }
        if let Some(v) = u.cpu_period {
            s.cpu_period = v;
        }
        if let Some(v) = &u.cpuset_cpus {
            s.cpuset_cpus = v.clone();
        }
        if let Some(v) = u.pids_limit {
            s.pids_limit = if v <= 0 { -1 } else { v };
        }
        if let Some(r) = &u.restart {
            let (name, max) = r.split_once(':').unwrap_or((r, "0"));
            if !["no", "always", "unless-stopped", "on-failure"].contains(&name) {
                bail!("invalid restart policy: unknown policy '{}'; use one of 'no', 'always', 'on-failure', or 'unless-stopped'", name);
            }
            if s.auto_remove && name != "no" {
                bail!("Restart policy cannot be updated because AutoRemove is enabled for the container");
            }
            s.restart_policy = name.into();
            s.restart_max = max.parse().unwrap_or(0);
        }
    }
    Ok(())
}

pub fn pause(c: &Container, frozen: bool) -> Result<()> {
    if frozen && !c.running() {
        bail!("Container {} is not running", c.id);
    }
    if !frozen && !c.state.paused {
        bail!("Container {} is not paused", c.id);
    }
    cgroup::freeze(&c.id, frozen)?;
    c.update_state(|s| s.paused = frozen)?;
    crate::events::container(if frozen { "pause" } else { "unpause" }, c, &[]);
    Ok(())
}

pub fn rename(c: &Container, new_name: &str) -> Result<()> {
    let new_name = new_name.trim_start_matches('/');
    container::validate_name(new_name).map_err(|e| anyhow!("Error when allocating new name: {}", e))?;
    let _l = util::lock_file(&container::containers_root().join(".names.lock"))?;
    let mut old = String::new();
    let c = c.update_config(|current| {
        if new_name == current.name {
            bail!("Renaming a container with the same name as its current name");
        }
        if let Some(holder) = container::name_holder(new_name)? {
            let holder = holder.id;
            bail!("Error when allocating new name: Conflict. The container name \"/{}\" is already in use by container \"{}\". You have to remove (or rename) that container to be able to reuse that name.", new_name, holder);
        }
        old = current.name.clone();
        current.name = new_name.to_string();
        Ok(())
    })?;
    crate::events::container("rename", &c, &[("oldName", &format!("/{}", old))]);
    Ok(())
}

pub fn kill(c: &Container, signal: &str) -> Result<()> {
    if !c.running() {
        bail!("cannot kill container: {}: container {} is not running", c.name, c.id);
    }
    let sig = signal_number(signal).map_err(|_| anyhow!("cannot kill container: {}: invalid signal: {}", c.name, signal))?;
    if sig == libc::SIGKILL || sig == libc::SIGTERM {
        c.update_state(|s| s.stopping = true)?;
    }
    if c.state.paused {
        let _ = cgroup::freeze(&c.id, false);
    }
    if unsafe { libc::kill(c.state.pid, sig) } != 0 {
        bail!("kill: {}", util::errno());
    }
    crate::events::container("kill", c, &[("signal", &sig.to_string())]);
    if sig == libc::SIGKILL {
        wait_stopped(&c.id, Duration::from_secs(10))?;
    }
    Ok(())
}

pub fn restore_after_boot() {
    let current = match fs::read_to_string("/proc/sys/kernel/random/boot_id") {
        Ok(s) => s.trim().to_string(),
        Err(_) => return,
    };
    let marker = util::root().join("boot_id");
    if fs::read_to_string(&marker).map(|s| s.trim() == current).unwrap_or(false) {
        return;
    }
    if !util::root().exists() {
        return;
    }
    let _l = match util::lock_file(&util::root().join(".boot.lock")) {
        Ok(l) => l,
        Err(_) => return,
    };
    if fs::read_to_string(&marker).map(|s| s.trim() == current).unwrap_or(false) {
        return;
    }
    let containers = match container::list_all() {
        Ok(containers) => containers,
        Err(e) => {
            eprintln!("cannot restore containers after boot: {:#}", e);
            return;
        }
    };
    let mut restart = Vec::new();
    for c in containers {
        match prepare_after_boot(&c) {
            Ok(Some(c)) => restart.push(c),
            Ok(None) => {},
            Err(e) => {
                eprintln!("cannot restore container {} after boot: {:#}", c.id, e);
                return;
            }
        }
    }
    if let Err(e) = util::write_atomic(&marker, current.as_bytes()) {
        eprintln!("cannot record boot recovery: {:#}", e);
        return;
    }
    for c in restart {
        if let Err(e) = start_detached(&c) {
            eprintln!("cannot restart container {} after boot: {:#}", c.id, e);
        }
    }
}

fn starts_after_boot(c: &Container) -> bool {
    match c.spec.restart_policy.as_str() {
        "always" => c.state.started_at > 0,
        "unless-stopped" => c.state.started_at > 0 && !c.state.stopping,
        _ => false,
    }
}

pub fn unchanged_by_reboot(c: &Container) -> bool {
    matches!(c.state.status.as_str(), "created" | "exited" | "dead") && !starts_after_boot(c)
}

fn prepare_after_boot(c: &Container) -> Result<Option<Container>> {
    let c = c.current()?;
    let wanted = starts_after_boot(&c);
    c.record_interruption()?;
    Ok(wanted.then_some(c))
}

pub fn exits_dir() -> PathBuf {
    util::root().join("exits")
}

pub fn record_exit(id: &str, code: i32) {
    let _ = fs::create_dir_all(exits_dir());
    let _ = fs::write(exits_dir().join(id), code.to_string());
}

pub fn recorded_exit(id: &str) -> Option<i32> {
    fs::read_to_string(exits_dir().join(id)).ok().and_then(|s| s.trim().parse().ok())
}

pub fn remove_files(c: &Container) -> Result<()> {
    remove_files_with_volumes(c, false)
}

fn remove_files_with_volumes(c: &Container, volumes: bool) -> Result<()> {
    container::remove_with(c, |current| {
        if current.running() || current.state.status == "restarting" {
            bail!(
                "cannot remove container \"{}\": container is running: stop the container before removing or force remove",
                current.name
            );
        }
        cgroup::remove(&current.id);
        network::release_all(current);
        if volumes || current.spec.auto_remove {
            remove_anonymous_volumes(current);
        }
        Ok(())
    })
}

fn remove_anonymous_volumes(c: &Container) {
    for m in &c.spec.mounts {
        if m.kind == "volume" && m.options.iter().any(|o| o == "anonymous") {
            let _ = image::remove_tree(&volumes_root().join(&m.name));
        }
    }
}

fn wait_monitor_exit(c: &Container) {
    let st: crate::container::State = util::read_json(&c.dir().join("state.json")).unwrap_or_default();
    let pid = st.monitor_pid;
    if pid <= 0 || pid == unsafe { libc::getpid() } {
        return;
    }
    let is_shim = |p: i32| {
        fs::read(format!("/proc/{}/cmdline", p))
            .map(|b| String::from_utf8_lossy(&b).contains(&c.id))
            .unwrap_or(false)
    };
    wait_until(Duration::from_secs(10), || !is_shim(pid));
}

pub fn remove(c: &Container, force: bool, volumes: bool) -> Result<()> {
    if c.running() || c.state.status == "restarting" {
        if !force {
            bail!(
                "cannot remove container \"{}\": container is running: stop the container before removing or force remove",
                c.name
            );
        }
        c.update_state(|s| s.stopping = true)?;
        if c.is_alive() {
            unsafe { libc::kill(c.state.pid, libc::SIGKILL) };
            crate::events::container("kill", c, &[("signal", &libc::SIGKILL.to_string())]);
        }
        wait_stopped(&c.id, Duration::from_secs(10))?;
    }
    wait_monitor_exit(c);
    remove_files_with_volumes(c, volumes)?;
    crate::events::container("destroy", c, &[]);
    Ok(())
}

pub fn wait_exit(c: &Container) -> Result<i32> {
    loop {
        match c.current() {
            Ok(cur) => {
                if cur.state.status != "running" && cur.state.status != "restarting" && cur.state.status != "created" {
                    return Ok(cur.state.exit_code);
                }
                if cur.state.status == "created" && cur.state.started_at == 0 && !cur.is_alive() {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
            }
            Err(e) if e.downcast_ref::<crate::errdefs::ContainerLookupError>().is_some() => return Ok(c.state.exit_code),
            Err(e) => return Err(e),
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct VolumeMeta {
    pub name: String,
    pub driver: String,
    pub created: i128,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub anonymous: bool,
    #[serde(default)]
    pub opts: BTreeMap<String, String>,
}

pub fn volumes_root() -> PathBuf {
    util::root().join("volumes")
}

pub fn create_volume(name: &str, driver: &str, opts: BTreeMap<String, String>, labels: BTreeMap<String, String>, anonymous: bool) -> Result<VolumeMeta> {
    let dir = volumes_root().join(name);
    let meta_p = dir.join("meta.json");
    if let Ok(m) = util::read_json::<VolumeMeta>(&meta_p) {
        if !driver.is_empty() && m.driver != driver {
            bail!("create {}: a volume with the same name already exists with another driver", name);
        }
        return Ok(m);
    }
    let driver = if driver.is_empty() { "local" } else { driver };
    if driver == "local" {
        fs::create_dir_all(dir.join("_data"))?;
    } else {
        crate::plugins::volume_create(driver, name, &opts)?;
        fs::create_dir_all(&dir)?;
    }
    let m = VolumeMeta { name: name.into(), driver: driver.into(), created: util::now_nanos(), labels, anonymous, opts };
    util::write_json(&meta_p, &m)?;
    crate::events::emit("volume", "create", name, &[("driver", driver)]);
    Ok(m)
}

pub fn volume_driver_of(name: &str) -> String {
    util::read_json::<VolumeMeta>(&volumes_root().join(name).join("meta.json")).map(|m| m.driver).unwrap_or_else(|_| "local".into())
}

pub fn volume_mountpoint(v: &VolumeMeta) -> String {
    if v.driver == "local" {
        return crate::runtime::volume_dir(&v.name).to_string_lossy().to_string();
    }
    crate::plugins::volume_get(&v.driver, &v.name)
        .map(|g| crate::managed::host_path(&v.driver, &g.mountpoint).to_string_lossy().to_string())
        .unwrap_or_default()
}

pub fn unmount_plugin_volumes(c: &Container) {
    for m in &c.spec.mounts {
        if m.kind == "volume" {
            let d = volume_driver_of(&m.name);
            if d != "local" {
                let _ = crate::plugins::volume_unmount(&d, &m.name, &c.id);
            } else if may_unmount_local(container::list_live(), c, &m.name) {
                let _ = unmount_local_volume(&m.name);
            }
        }
    }
}

/// Whether `c` leaving may unmount local volume `name`: no other running
/// container (in `live`) mounts it. A failed read keeps it mounted.
fn may_unmount_local(live: Result<Vec<Container>>, c: &Container, name: &str) -> bool {
    match live {
        Ok(live) => !live.iter().any(|o| o.id != c.id && o.running() && o.spec.mounts.iter().any(|x| x.kind == "volume" && x.name == name)),
        Err(e) => {
            eprintln!("cannot check users of volume {} before unmount: {:#}", name, e);
            false
        }
    }
}

fn is_mountpoint(dir: &Path) -> bool {
    let d = dir.to_string_lossy();
    fs::read_to_string("/proc/self/mountinfo").unwrap_or_default().lines().any(|l| l.split_whitespace().nth(4) == Some(&*d))
}

pub fn mount_local_volume(name: &str) -> Result<()> {
    let Ok(meta) = util::read_json::<VolumeMeta>(&volumes_root().join(name).join("meta.json")) else { return Ok(()) };
    if meta.driver != "local" || !(meta.opts.contains_key("type") || meta.opts.contains_key("device")) {
        return Ok(());
    }
    let dir = crate::runtime::volume_dir(name);
    if is_mountpoint(&dir) {
        return Ok(());
    }
    let mut flags: libc::c_ulong = 0;
    let mut data = Vec::new();
    for o in meta.opts.get("o").map(|o| o.split(',').filter(|x| !x.is_empty()).collect::<Vec<_>>()).unwrap_or_default() {
        match o {
            "bind" => flags |= libc::MS_BIND,
            "rbind" => flags |= libc::MS_BIND | libc::MS_REC,
            "ro" => flags |= libc::MS_RDONLY,
            "nosuid" => flags |= libc::MS_NOSUID,
            "nodev" => flags |= libc::MS_NODEV,
            "noexec" => flags |= libc::MS_NOEXEC,
            other => data.push(other),
        }
    }
    let fstype = meta.opts.get("type").map(String::as_str).filter(|t| *t != "none");
    let device = meta.opts.get("device").map(String::as_str).unwrap_or("none");
    let data = data.join(",");
    crate::mounts::mount(Some(device), &dir, fstype, flags, Some(&data).filter(|d| !d.is_empty()).map(String::as_str))
        .with_context(|| format!("error while mounting volume '{}'", dir.display()))?;
    let restrictions = flags & (libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC);
    if flags & libc::MS_BIND != 0 && restrictions != 0 {
        if let Err(e) = crate::mounts::mount(None, &dir, None, libc::MS_REMOUNT | libc::MS_BIND | restrictions, None) {
            unmount_local_volume(name)?;
            return Err(e).with_context(|| format!("error while mounting volume '{}'", dir.display()));
        }
    }
    Ok(())
}

fn unmount_local_volume(name: &str) -> Result<()> {
    let dir = crate::runtime::volume_dir(name);
    if is_mountpoint(&dir) && unsafe { libc::umount2(util::cstr(&dir.to_string_lossy()).as_ptr(), libc::MNT_DETACH) } != 0 {
        bail!("unmount volume {}: {}", name, util::errno());
    }
    Ok(())
}

pub fn list_volumes() -> Vec<VolumeMeta> {
    let mut out = local_volume_metas();
    let mut drivers: Vec<String> = crate::managed::list().into_iter().filter(|p| p.enabled && p.implements("VolumeDriver")).map(|p| p.short_name()).collect();
    drivers.extend(crate::plugins::legacy_names("VolumeDriver"));
    for d in drivers {
        for v in crate::plugins::volume_list(&d).unwrap_or_default() {
            if !out.iter().any(|m| m.name == v.name) {
                out.push(VolumeMeta { name: v.name, driver: d.clone(), created: 0, labels: BTreeMap::new(), anonymous: false, opts: BTreeMap::new() });
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn local_volume_metas() -> Vec<VolumeMeta> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(volumes_root()) {
        for e in rd.flatten() {
            if let Ok(m) = util::read_json::<VolumeMeta>(&e.path().join("meta.json")) {
                out.push(m);
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Names of the volumes any container (running or not) mounts: one load of
/// every container, for checking many volumes (`volume_in_use` per volume
/// loads every container per volume).
pub fn volumes_in_use() -> Result<std::collections::HashSet<String>> {
    Ok(container::list_all()?
        .iter()
        .flat_map(|c| c.spec.mounts.iter().filter(|m| m.kind == "volume").map(|m| m.name.clone()))
        .collect())
}

/// The volumes `docker volume ls` lists for `filter` (CLI and API): the
/// containers are read only when the filter needs to know which volumes
/// are in use (`dangling`), and a failed read fails the listing.
pub fn filtered_volumes(filter: &crate::filters::VolumeFilter) -> Result<Vec<VolumeMeta>> {
    let used = if filter.needs_used() { volumes_in_use()? } else { Default::default() };
    Ok(list_volumes().into_iter().filter(|v| filter.matches(v, |n| used.contains(n))).collect())
}

/// The newest container (running or not) that mounts volume `name`.
pub fn volume_in_use(name: &str) -> Result<Option<String>> {
    Ok(container::volume_users(name)?.into_iter().next().map(|c| c.id))
}

pub fn remove_volume(name: &str, force: bool) -> Result<()> {
    let dir = volumes_root().join(name);
    let meta: VolumeMeta = match util::read_json(&dir.join("meta.json")) {
        Ok(m) => m,
        Err(_) => match list_volumes().into_iter().find(|v| v.name == name) {
            Some(v) => v,
            None if force => return Ok(()),
            None => bail!("get {}: no such volume", name),
        },
    };
    if !force {
        if let Some(id) = volume_in_use(name)? {
            bail!("remove {}: volume is in use - [{}]", name, id);
        }
    }
    if meta.driver != "local" {
        crate::plugins::volume_remove(&meta.driver, name)?;
    } else {
        unmount_local_volume(name)?;
    }
    image::remove_tree(&dir)?;
    crate::events::emit("volume", "destroy", name, &[("driver", &meta.driver)]);
    Ok(())
}

/// Removes stopped containers selected by `pf`; returns their IDs and the bytes freed.
pub fn prune_containers(pf: &crate::filters::PruneFilter) -> Result<(Vec<String>, u64)> {
    let mut removed = Vec::new();
    let mut freed = 0;
    for c in container::list_all()? {
        if !c.running() && c.state.status != "restarting" && pf.matches(&c.spec.labels, c.created) {
            freed += util::dir_size(&c.upper());
            remove(&c, false, false)?;
            removed.push(c.id);
        }
    }
    Ok((removed, freed))
}

/// One entry of an image prune report, as in moby's `ImageDeleteResponseItem`.
pub enum ImagePruned {
    Untagged(String),
    Deleted(String),
}

/// Removes images no container uses: dangling ones, or every unused one with `all`.
pub fn prune_images(all: bool, pf: &crate::filters::PruneFilter) -> Result<(Vec<ImagePruned>, u64)> {
    let used: Vec<String> = container::list_all()?.into_iter().map(|c| c.spec.image_id).collect();
    let mut out = Vec::new();
    for img in image::list()? {
        let labels = img.config.config.labels.clone().unwrap_or_default();
        if used.contains(&img.id) || !(all || img.dangling()) || !pf.matches(&labels, img.created_nanos()) {
            continue;
        }
        out.extend(img.tags.iter().map(|t| ImagePruned::Untagged(t.clone())));
        image::delete(&img.id)?;
        out.push(ImagePruned::Deleted(img.id.clone()));
    }
    Ok((out, image::gc_layers()?))
}

/// Removes user-defined networks no container is attached to.
pub fn prune_networks(pf: &crate::filters::PruneFilter) -> Result<Vec<String>> {
    let used: Vec<String> = container::list_all()?.into_iter().flat_map(|c| c.network_names()).collect();
    let mut removed = Vec::new();
    for n in network::list()? {
        if crate::filters::network_is_custom(&n) && !used.contains(&n.name) && pf.matches(&n.labels, n.created) {
            network::remove(&n.name)?;
            removed.push(n.name);
        }
    }
    Ok(removed)
}

/// Removes unused volumes: anonymous ones, or named ones too with `all`.
pub fn prune_volumes(all: bool, pf: &crate::filters::PruneFilter) -> Result<(Vec<String>, u64)> {
    let mut removed = Vec::new();
    let mut freed = 0;
    let candidates: Vec<_> = list_volumes().into_iter().filter(|v| (all || v.anonymous) && pf.labels_match(&v.labels)).collect();
    if candidates.is_empty() {
        return Ok((removed, freed));
    }
    let used = volumes_in_use()?;
    let mut unused = Vec::new();
    for v in candidates {
        if !used.contains(&v.name) && volume_in_use(&v.name)?.is_none() {
            unused.push(v);
        }
    }
    for v in unused {
        // remove_volume re-checks that the volume is unused right before removing it.
        freed += util::dir_size(&volumes_root().join(&v.name));
        remove_volume(&v.name, false)?;
        removed.push(v.name);
    }
    Ok((removed, freed))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each child runs exactly one case. FAST_DOCKER_ROOT never changes underneath
    // the other tests in the parent test process.
    fn isolated_store_case(test: &str, body: impl FnOnce()) {
        if std::env::var("FAST_DOCKER_OPS_STORE_TEST").as_deref() == Ok(test) {
            body();
            return;
        }
        let root = std::env::temp_dir().join(format!("fast-docker-ops-store-{}", util::random_id()));
        fs::create_dir_all(&root).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("FAST_DOCKER_OPS_STORE_TEST", test)
            .env("FAST_DOCKER_ROOT", &root)
            .output().unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert!(result.status.success(), "child case failed: {}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
    }

    #[test]
    fn stale_failed_start_cannot_remove_a_replacement_or_its_volume() {
        isolated_store_case("ops::tests::stale_failed_start_cannot_remove_a_replacement_or_its_volume", || {
            let mut old = Container { id: format!("{:064x}", 1), name: "old".into(), created: 1, ..Default::default() };
            old.spec.auto_remove = true;
            old.spec.mounts.push(Mount { kind: "volume".into(), name: "protected".into(), options: vec!["anonymous".into()], ..Default::default() });
            old.create().unwrap();
            container::remove_dir(&old).unwrap();
            let mut replacement = old.clone();
            replacement.name = "replacement".into();
            replacement.create().unwrap();
            replacement.update_state(|s| s.status = "created".into()).unwrap();
            let payload = volumes_root().join("protected/_data/keep");
            fs::create_dir_all(payload.parent().unwrap()).unwrap();
            fs::write(&payload, b"replacement data").unwrap();
            let config = replacement.dir().join("config.json");
            let before = fs::read(&config).unwrap();

            // The stale handle fails before a shim is started. Auto-remove
            // cleanup must retain that handle, not reload the replacement.
            assert!(start_with_clients(&old, 0).is_err());
            assert_eq!(fs::read(&config).unwrap(), before);
            assert_eq!(fs::read(&payload).unwrap(), b"replacement data");
            assert_eq!(Container::load(&old.id).unwrap().incarnation, replacement.incarnation);
        });
    }

    #[test]
    fn waits_report_corrupt_state_without_claiming_success() {
        isolated_store_case("ops::tests::waits_report_corrupt_state_without_claiming_success", || {
            let mut c = Container { id: format!("{:064x}", 2), name: "waiter".into(), created: 1, ..Default::default() };
            c.create().unwrap();
            let state = c.dir().join("state.json");
            fs::write(&state, b"{broken").unwrap();
            assert!(wait_exit(&c).is_err());
            assert!(wait_stopped(&c.id, Duration::ZERO).is_err());
            assert_eq!(fs::read(&state).unwrap(), b"{broken");
            util::write_json(&state, &container::State { status: "exited".into(), exit_code: 17, ..Default::default() }).unwrap();
            assert_eq!(wait_exit(&c).unwrap(), 17);
            assert_eq!(wait_stopped(&c.id, Duration::ZERO).unwrap().unwrap().state.exit_code, 17);
        });
    }

    #[test]
    fn removal_rechecks_latest_running_state_before_cleanup() {
        isolated_store_case("ops::tests::removal_rechecks_latest_running_state_before_cleanup", || {
            let mut c = Container { id: format!("{:064x}", 3), name: "became-running".into(), created: 1, ..Default::default() };
            c.spec.mounts.push(Mount { kind: "volume".into(), name: "protected".into(), options: vec!["anonymous".into()], ..Default::default() });
            c.create().unwrap();
            let payload = volumes_root().join("protected/_data/keep");
            fs::create_dir_all(payload.parent().unwrap()).unwrap();
            fs::write(&payload, b"live container data").unwrap();
            let config = fs::read(c.dir().join("config.json")).unwrap();
            let pid = unsafe { libc::getpid() };
            let pid_start = util::process_start_time(pid).unwrap();
            for status in ["running", "restarting"] {
                c.update_state(|s| {
                    s.status = status.into();
                    s.pid = pid;
                    s.pid_start = pid_start;
                }).unwrap();
                let state = fs::read(c.dir().join("state.json")).unwrap();
                let error = remove(&c, false, true).unwrap_err();
                assert!(error.to_string().contains("container is running"), "{error:#}");
                assert_eq!(fs::read(c.dir().join("config.json")).unwrap(), config);
                assert_eq!(fs::read(c.dir().join("state.json")).unwrap(), state);
                assert_eq!(fs::read(&payload).unwrap(), b"live container data");
            }
            c.update_state(|s| { s.status = "exited".into(); s.pid = 0; }).unwrap();
            remove(&c, false, true).unwrap();
            assert!(!c.dir().exists());
            assert!(!payload.exists());
        });
    }

    #[test]
    fn boot_recovery_does_not_adopt_recreated_containers() {
        isolated_store_case("ops::tests::boot_recovery_does_not_adopt_recreated_containers", || {
            let mut old = Container { id: format!("{:064x}", 4), name: "boot-old".into(), created: 1, ..Default::default() };
            old.spec.restart_policy = "always".into();
            old.create().unwrap();
            old.update_state(|s| { s.status = "exited".into(); s.started_at = 1; }).unwrap();
            assert!(prepare_after_boot(&old).unwrap().is_some());
            container::remove_dir(&old).unwrap();
            let mut replacement = old.clone();
            replacement.name = "boot-replacement".into();
            replacement.create().unwrap();
            replacement.update_state(|s| s.status = "created".into()).unwrap();
            let config = fs::read(replacement.dir().join("config.json")).unwrap();
            let state = fs::read(replacement.dir().join("state.json")).unwrap();
            assert!(prepare_after_boot(&old).is_err());
            assert_eq!(fs::read(replacement.dir().join("config.json")).unwrap(), config);
            assert_eq!(fs::read(replacement.dir().join("state.json")).unwrap(), state);
            assert!(prepare_after_boot(&replacement).unwrap().is_none());
            fs::write(replacement.dir().join("state.json"), b"{broken").unwrap();
            assert!(prepare_after_boot(&replacement).is_err());
            assert_eq!(fs::read(replacement.dir().join("state.json")).unwrap(), b"{broken");
        });
    }

    #[test]
    fn boot_recovery_records_when_and_how_interrupted_containers_ended() {
        isolated_store_case("ops::tests::boot_recovery_records_when_and_how_interrupted_containers_ended", || {
            let recovered = |n: u32, before: container::State| {
                let mut c = Container { id: format!("{n:064x}"), name: format!("boot-{n}"), created: 1, ..Default::default() };
                c.create().unwrap();
                c.update_state(|s| *s = before).unwrap();
                prepare_after_boot(&c).unwrap();
                c.current().unwrap().state
            };
            let state = |status: &str, started_at, finished_at, exit_code| container::State { status: status.into(), started_at, finished_at, exit_code, ..Default::default() };
            let before = util::now_nanos();
            for (n, interrupted) in [state("running", 10, 0, 0), state("running", 10, 5, 0)].into_iter().enumerate() {
                let s = recovered(n as u32, interrupted);
                assert_eq!((s.status.as_str(), s.exit_code), ("exited", 137));
                assert!((before..=util::now_nanos()).contains(&s.finished_at), "{}", s.finished_at);
            }
            for (n, ended) in [state("exited", 10, 20, 0), state("exited", 10, 20, 3), state("restarting", 10, 20, 3)].into_iter().enumerate() {
                let want = (ended.finished_at, ended.exit_code);
                let s = recovered(n as u32 + 10, ended);
                assert_eq!((s.status.as_str(), s.finished_at, s.exit_code), ("exited", want.0, want.1));
            }
        });
    }

    #[test]
    fn a_reboot_changes_containers_that_run_or_start_again() {
        let unchanged = |status: &str, restart_policy: &str, started_at, stopping| {
            let mut c = Container::default();
            c.spec.restart_policy = restart_policy.into();
            c.state = container::State { status: status.into(), started_at, stopping, ..Default::default() };
            unchanged_by_reboot(&c)
        };
        for status in ["running", "restarting", "paused", "removing"] {
            assert!(!unchanged(status, "no", 10, false), "{status}");
        }
        assert!(unchanged("exited", "no", 10, false));
        assert!(unchanged("exited", "on-failure", 10, false));
        assert!(unchanged("created", "always", 0, false));
        assert!(!unchanged("exited", "always", 10, true));
        assert!(unchanged("exited", "unless-stopped", 10, true));
        assert!(!unchanged("exited", "unless-stopped", 10, false));
    }

    fn rejects(f: impl FnOnce(&mut CreateOpts)) -> String {
        let mut o = CreateOpts::for_image("alpine");
        f(&mut o);
        let e = validate_create(&o).unwrap_err();
        assert!(e.downcast_ref::<crate::errdefs::InvalidParameter>().is_some(), "{} is not an invalid-parameter error", e);
        e.to_string()
    }

    #[test]
    fn create_requests_are_validated_like_the_daemon() {
        assert!(validate_create(&CreateOpts::for_image("alpine")).is_ok());
        assert_eq!(rejects(|o| o.workdir = Some("rel".into())), "the working directory 'rel' is invalid, it needs to be an absolute path");
        assert_eq!(rejects(|o| o.runtime = "kata".into()), "unknown or invalid runtime name: kata");
        assert_eq!(rejects(|o| o.spec.restart_policy = "sometimes".into()), "invalid restart policy: unknown policy 'sometimes'; use one of 'no', 'always', 'on-failure', or 'unless-stopped'");
        assert_eq!(
            rejects(|o| {
                o.spec.restart_policy = "always".into();
                o.spec.auto_remove = true;
            }),
            "conflicting options: cannot specify both --restart and --rm"
        );
        assert_eq!(
            rejects(|o| {
                o.publish = vec!["80".into()];
                o.spec.network = "container:web".into();
            }),
            "conflicting options: port publishing and the container type network mode"
        );
        assert_eq!(rejects(|o| o.spec.blkio_weight = 5), "Range of blkio weight is from 10 to 1000");
        assert_eq!(rejects(|o| o.spec.log_driver = "bogus".into()), "error looking up logging plugin bogus: plugin \"bogus\" not found");
    }

    #[test]
    fn auto_remove_without_restart_is_fine() {
        let mut o = CreateOpts::for_image("alpine");
        o.spec.auto_remove = true;
        o.spec.restart_policy = "no".into();
        assert!(validate_create(&o).is_ok());
    }
}

#[cfg(test)]
#[path = "bug_pbt/ops_store.rs"]
mod bug_pbt_store;

#[cfg(test)]
#[path = "bug_pbt/ops.rs"]
mod bug_pbt;

#[cfg(test)]
#[path = "bug_pbt/ops_g2.rs"]
mod bug_pbt_g2;

#[cfg(test)]
#[path = "bug_pbt/ops_g8.rs"]
pub(crate) mod bug_pbt_g8;

#[cfg(test)]
#[path = "bug_pbt/ops_g4b.rs"]
mod bug_pbt_g4b;

#[cfg(test)]
#[path = "bug_pbt/ops_g9.rs"]
mod bug_pbt_g9;
