use super::*;
use crate::engine::{self, enc, query, status_of, Api, ConnectError};
use crate::remote::{self, container, label_text, list, text};
use serde_json::Map;

fn flag(on: bool) -> &'static str {
    if on { "1" } else { "" }
}

fn each_name(names: &[String], mut f: impl FnMut(&str) -> Result<()>) -> Result<i32> {
    let mut code = 0;
    for n in names {
        match f(n) {
            Ok(()) => {}
            Err(e) if e.is::<ConnectError>() => return Err(e),
            Err(e) => {
                eprintln!("Error response from daemon: {e:#}");
                code = 1;
            }
        }
    }
    Ok(code)
}

fn act(names: &[String], method: &str, path: impl Fn(&str) -> String) -> Result<i32> {
    each_name(names, |n| {
        Api.call(method, &path(&enc(n)), None)?;
        println!("{n}");
        Ok(())
    })
}

fn remove(names: &[String], force: bool, path: impl Fn(&str) -> String) -> Result<i32> {
    each_name(names, |n| {
        match Api.delete(&path(&enc(n))) {
            Err(e) if force && engine::not_found(&e) => return Ok(()),
            other => other?,
        };
        println!("{n}");
        Ok(())
    })
}

fn confirm(force: bool, warning: &str) -> Result<bool> {
    if force {
        return Ok(true);
    }
    print!("WARNING! {warning}\nAre you sure you want to continue? [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

fn short(id: &str, full: bool) -> String {
    if full { id.to_string() } else { id.trim_start_matches("sha256:").chars().take(12).collect() }
}

fn seconds(v: &Value) -> i128 {
    v.as_i64().unwrap_or(0) as i128 * 1_000_000_000
}

fn inspect_each(names: &[String], fmt: Option<&str>, path: impl Fn(&str) -> String) -> Result<i32> {
    let mut out = Vec::new();
    let code = each_name(names, |n| {
        out.push(Api.get(&path(&enc(n)))?);
        Ok(())
    })?;
    print_inspect(&out, fmt)?;
    Ok(code)
}

pub(super) fn dispatch(cmd: Cmd) -> Result<i32> {
    match cmd {
        Cmd::Run(a) => run(a, true),
        Cmd::Create(a) => run(a, false),
        Cmd::Start { checkpoint, checkpoint_dir, attach, interactive, containers, .. } => {
            if attach || interactive {
                if containers.len() != 1 {
                    return Err(client_err("you cannot start and attach multiple containers at once"));
                }
                return remote::run_attached(&containers[0], interactive, true);
            }
            let q = query(&[("checkpoint", checkpoint.as_deref().unwrap_or_default()), ("checkpoint-dir", checkpoint_dir.as_deref().unwrap_or_default())]);
            act(&containers, "POST", |n| format!("/containers/{n}/start{q}"))
        }
        Cmd::Stop { time, signal, containers } => stop(&containers, "stop", time, signal),
        Cmd::Restart { time, signal, containers } => stop(&containers, "restart", time, signal),
        Cmd::Kill { signal, containers } => act(&containers, "POST", |n| format!("/containers/{n}/kill{}", query(&[("signal", &signal)]))),
        Cmd::Rm { force, volumes, link, containers } => {
            let q = query(&[("force", flag(force)), ("v", flag(volumes)), ("link", flag(link))]);
            remove(&containers, force, |n| format!("/containers/{n}{q}"))
        }
        Cmd::Pause { containers } => act(&containers, "POST", |n| format!("/containers/{n}/pause")),
        Cmd::Unpause { containers } => act(&containers, "POST", |n| format!("/containers/{n}/unpause")),
        Cmd::Wait { containers } => each_name(&containers, |n| {
            println!("{}", remote::exit_status(&Api.post(&format!("/containers/{}/wait", enc(n)), None)?)?);
            Ok(())
        }),
        Cmd::Ps { all, quiet, no_trunc, latest, last, size, filter, format } => ps(all, quiet, no_trunc, if latest { Some(1) } else { last }, size, filter, format),
        Cmd::Logs { follow, tail, timestamps, details, since, until, container } => {
            let q = remote::LogQuery { follow, tail: tail.as_deref(), timestamps, details, since: since.as_deref().and_then(log_time), until: until.as_deref().and_then(log_time) };
            let (body, tty) = remote::logs(&container, &q)?;
            engine::print_stream(body, tty)?;
            Ok(0)
        }
        Cmd::Exec { detach, interactive, tty, env, env_file, user, workdir, privileged, container, cmd, .. } => {
            let env = client_env(&env, &env_file)?;
            remote::exec(&container, &ExecOpts { cmd, tty, interactive, detach, env, user, workdir, privileged, console_size: format::console_size() })
        }
        Cmd::Inspect { format, kind, names, size } => inspect_any(names, format, kind, size),
        Cmd::Search { limit, filter, no_trunc, format, term } => {
            let limit = limit.to_string();
            let found = Api.get(&format!("/images/search{}", query(&[("term", &term), ("limit", &limit), ("filters", &engine::filters(&filter)?)])))?;
            show_search(list(&found), no_trunc, format)
        }
        Cmd::Pull { quiet, platform, all_tags, image } => {
            if !quiet && !all_tags && !image.contains('@') && image.rsplit('/').next().is_some_and(|n| !n.contains(':')) {
                println!("Using default tag: latest");
            }
            let mut out: Box<dyn Write> = if quiet { Box::new(std::io::sink()) } else { Box::new(std::io::stdout()) };
            remote::pull(&image, platform.as_deref(), all_tags, &mut out)?;
            println!("{}", crate::reference::Reference::parse(&image)?.full_string());
            Ok(0)
        }
        Cmd::Push { quiet, image } => {
            remote::push(&image, quiet, &mut std::io::stdout())?;
            if quiet {
                println!("{}", crate::reference::Reference::parse(&image)?.full_string());
            }
            Ok(0)
        }
        Cmd::Images { all, quiet, no_trunc, digests, filter, format, repository } => images(all, quiet, no_trunc, digests, filter, format, repository),
        Cmd::Rmi { force, no_prune, images } => each_name(&images, |n| {
            for e in list(&Api.delete(&format!("/images/{}{}", enc(n), query(&[("force", flag(force)), ("noprune", flag(no_prune))])))?) {
                for (key, word) in [("Untagged", "Untagged"), ("Deleted", "Deleted")] {
                    if let Some(v) = e[key].as_str() {
                        println!("{word}: {v}");
                    }
                }
            }
            Ok(())
        }),
        Cmd::Tag { source, target } => {
            let (repo, tag) = target.rsplit_once(':').filter(|(_, t)| !t.contains('/')).unwrap_or((&target, "latest"));
            Api.post(&format!("/images/{}/tag{}", enc(&source), query(&[("repo", repo), ("tag", tag)])), None)?;
            Ok(0)
        }
        Cmd::Version { format } => version(format),
        Cmd::Info { format } => info(format),
        Cmd::Update { memory, memory_swap, memory_reservation, cpus, cpu_shares, cpu_quota, cpu_period, cpuset_cpus, pids_limit, restart, containers } => {
            let mut body = Map::new();
            let mut set = |k: &str, v: Option<Value>| {
                if let Some(v) = v {
                    body.insert(k.into(), v);
                }
            };
            let size = |v: &Option<String>| -> Result<Option<Value>> { v.as_deref().map(|s| if s == "-1" { Ok(-1) } else { util::parse_bytes(s) }).transpose().map(|n| n.map(|n| json!(n))) };
            set("Memory", size(&memory)?);
            set("MemorySwap", size(&memory_swap)?);
            set("MemoryReservation", size(&memory_reservation)?);
            set("NanoCpus", cpus.map(|c| json!((c * 1e9) as i64)));
            set("CpuShares", cpu_shares.map(|v| json!(v)));
            set("CpuQuota", cpu_quota.map(|v| json!(v)));
            set("CpuPeriod", cpu_period.map(|v| json!(v)));
            set("CpusetCpus", cpuset_cpus.map(|v| json!(v)));
            set("PidsLimit", pids_limit.map(|v| json!(v)));
            set("RestartPolicy", restart.as_deref().map(restart_policy).transpose()?);
            let body = Value::Object(body);
            each_name(&containers, |n| {
                let r = Api.post(&format!("/containers/{}/update", enc(n)), Some(&body))?;
                list(&r["Warnings"]).for_each(|w| eprintln!("WARNING: {}", text(w)));
                println!("{n}");
                Ok(())
            })
        }
        Cmd::Rename { container, new_name } => Api.post(&format!("/containers/{}/rename{}", enc(&container), query(&[("name", &new_name)])), None).map(|_| 0),
        Cmd::Port { container: name, port } => port_list(&name, port),
        Cmd::Top { container, ps_args } => {
            let v = Api.get(&format!("/containers/{}/top{}", enc(&container), query(&[("ps_args", &ps_args.join(" "))])))?;
            let cells = |row: &Value| list(row).map(|c| text(c).to_string()).collect::<Vec<_>>();
            let rows: Vec<Vec<String>> = std::iter::once(cells(&v["Titles"])).chain(list(&v["Processes"]).map(cells)).collect();
            print!("{}", format::tabwrite(&rows));
            Ok(0)
        }
        Cmd::Stats { all, no_stream, no_trunc, format, containers } => {
            let pick = || -> Result<Vec<(String, String)>> {
                if containers.is_empty() {
                    let found = Api.get(&format!("/containers/json{}", query(&[("all", flag(all))])))?;
                    return Ok(list(&found).map(|c| (text(&c["Id"]).to_string(), name_of(c))).collect());
                }
                containers.iter().map(|n| container(n).map(|c| (text(&c["Id"]).to_string(), text(&c["Name"]).trim_start_matches('/').to_string()))).collect()
            };
            remote::stats(pick, no_stream, no_trunc, format)
        }
        Cmd::Attach { no_stdin, sig_proxy, container, .. } => remote::attach(&container, no_stdin, sig_proxy),
        Cmd::Cp { src, dst, follow, archive, quiet } => {
            crate::transfer::cp_remote(&src, &dst, follow, archive, None)?;
            if !quiet && dst != "-" {
                eprintln!("Successfully copied {src} to {dst}");
            }
            Ok(0)
        }
        Cmd::Diff { container } => {
            for c in list(&Api.get(&format!("/containers/{}/changes", enc(&container)))?) {
                println!("{} {}", ["C", "A", "D"].get(c["Kind"].as_u64().unwrap_or(0) as usize).unwrap_or(&"?"), text(&c["Path"]));
            }
            Ok(0)
        }
        Cmd::Commit { author, message, change, pause, container, repository } => {
            let (repo, tag) = split_repo(repository.as_deref());
            let mut q = vec![("container", container.as_str()), ("repo", repo), ("tag", tag), ("author", author.as_deref().unwrap_or_default()), ("comment", message.as_deref().unwrap_or_default()), ("pause", if pause { "1" } else { "0" })];
            q.extend(change.iter().map(|c| ("changes", c.as_str())));
            println!("{}", text(&Api.post(&format!("/commit{}", query(&q)), None)?["Id"]));
            Ok(0)
        }
        Cmd::Save { output, images } => {
            let names: Vec<(&str, &str)> = images.iter().map(|i| ("names", i.as_str())).collect();
            remote::download(&format!("/images/get{}", query(&names)), output.as_deref()).map(|_| 0)
        }
        Cmd::Load { input, quiet } => {
            let resp = Api.upload("POST", &format!("/images/load{}", query(&[("quiet", flag(quiet))])), &[], |out| {
                match &input {
                    Some(f) => std::io::copy(&mut std::fs::File::open(f).with_context(|| format!("open {f}"))?, out)?,
                    None if crate::tty::is_tty(0) => return Err(client_err("requested load from stdin, but stdin is empty")),
                    None => std::io::copy(&mut std::io::stdin().lock(), out)?,
                };
                Ok(())
            })?;
            remote::progress(resp.checked()?.body, &mut std::io::stdout())?;
            Ok(0)
        }
        Cmd::Export { output, container } => remote::export(&container, output.as_deref()).map(|_| 0),
        Cmd::Import { change, message, file, repository } => import(&change, message.as_deref(), &file, repository.as_deref()),
        Cmd::History { no_trunc, quiet, format, image, .. } => {
            let layers = Api.get(&format!("/images/{}/history", enc(&image)))?;
            let rows = list(&layers)
                .map(|h| {
                    let created = seconds(&h["Created"]);
                    let by = text(&h["CreatedBy"]);
                    let by = if !no_trunc && by.chars().count() > 45 { by.chars().take(44).chain(['…']).collect() } else { by.to_string() };
                    json!({"ID": short(text(&h["Id"]), no_trunc), "CreatedSince": util::ago(created), "CreatedAt": util::rfc3339(created), "CreatedBy": by, "Size": util::human_size(h["Size"].as_u64().unwrap_or(0)), "Comment": h["Comment"]})
                })
                .collect();
            crate::transfer::show_history(rows, quiet, format).map(|_| 0)
        }
        Cmd::Build { tag, file, build_arg, no_cache, quiet, target, label, platform, pull, context, secret, ssh, build_context, add_host, call, check, .. } => {
            if check || call.is_some_and(|c| c != "build") {
                return Err(client_err("--check and --call read the Dockerfile with fast-docker's own builder; run them with --context default"));
            }
            let named_contexts = build_context.iter().map(|c| crate::build::parse_named_context(c)).collect::<Result<Vec<_>>>()?;
            let o = crate::build::BuildOpts { tags: tag, attest_names: vec![], provenance: None, sbom: None, dockerfile: file, build_args: build_arg, no_cache, quiet, target, labels: label, platform, pull, context, secrets: secret, ssh, session: None, named_contexts, extra_hosts: add_host };
            let id = remote::build(&o, &mut std::io::stderr())?;
            if quiet {
                println!("{id}");
            }
            Ok(0)
        }
        Cmd::Checkpoint(c) => checkpoint(c),
        Cmd::Plugin(p) => plugin(p),
        Cmd::Events { since, until, filter, format } => {
            let parse = |v: &Option<String>| v.as_deref().and_then(crate::events::parse_time);
            let print = event_printer(format.as_deref())?;
            remote::events(parse(&since), parse(&until), &engine::filters(&filter)?, print)?;
            Ok(0)
        }
        Cmd::Network(n) => network_command(n),
        Cmd::Volume(v) => volume(v),
        Cmd::System(s) => system(s),
        Cmd::Builder(b) => builder(b),
        Cmd::ContainerPrune { force, filter } => {
            if !confirm(force, "This will remove all stopped containers.")? {
                return Ok(0);
            }
            let freed = prune("/containers/prune", &filter, &[], "ContainersDeleted", "Deleted Containers:")?;
            reclaimed(freed)
        }
        Cmd::ImagePrune { all, force, filter } => {
            if !confirm(force, if all { "This will remove all images without at least one container associated to them." } else { "This will remove all dangling images." })? {
                return Ok(0);
            }
            reclaimed(prune_images(all, &filter)?)
        }
        local @ (Cmd::Login { .. } | Cmd::Logout { .. } | Cmd::Swarm(_) | Cmd::Node(_) | Cmd::Service(_) | Cmd::Secret(_) | Cmd::Config(_) | Cmd::Stack(_) | Cmd::Compose(_)) => super::dispatch(local),
    }
}

fn name_of(summary: &Value) -> String {
    text(&summary["Names"][0]).trim_start_matches('/').to_string()
}

fn split_repo(reference: Option<&str>) -> (&str, &str) {
    let r = reference.unwrap_or_default();
    r.rsplit_once(':').filter(|(_, t)| !t.contains('/')).unwrap_or((r, ""))
}

fn stop(names: &[String], verb: &str, time: Option<i64>, signal: Option<String>) -> Result<i32> {
    let time = time.map(|t| t.to_string()).unwrap_or_default();
    act(names, "POST", |n| format!("/containers/{n}/{verb}{}", query(&[("t", &time), ("signal", signal.as_deref().unwrap_or_default())])))
}

pub fn client_env(env: &[String], files: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for f in files {
        out.extend(read_kv_file(f, crate::vmguest::client_var)?);
    }
    out.extend(env.iter().cloned());
    Ok(out.into_iter().map(|e| if e.contains('=') { e } else { crate::vmguest::client_var(&e).map(|v| format!("{e}={v}")).unwrap_or(e) }).collect())
}

fn restart_policy(spec: &str) -> Result<Value> {
    let (name, max) = spec.split_once(':').unwrap_or((spec, "0"));
    let max: i64 = max.parse().map_err(|_| client_err("invalid restart policy format: maximum retry count must be an integer"))?;
    Ok(json!({"Name": name, "MaximumRetryCount": max}))
}

fn absolute_source(source: &str) -> Result<String> {
    if source == "~" || source.starts_with("~/") {
        return Ok(format!("{}{}", crate::vmguest::client_var("HOME").unwrap_or_default(), &source[1..]));
    }
    if source.starts_with('.') {
        return Ok(std::path::absolute(source)?.components().collect::<std::path::PathBuf>().to_string_lossy().to_string());
    }
    Ok(source.to_string())
}

fn mount(spec: &str) -> Result<Value> {
    let mut m = json!({"Type": "volume"});
    let on = |v: &str| !matches!(v, "false" | "0");
    for kv in spec.split(',') {
        let (k, v) = kv.split_once('=').unwrap_or((kv, "true"));
        match k {
            "type" => m["Type"] = json!(v),
            "source" | "src" => m["Source"] = json!(v),
            "target" | "destination" | "dst" => m["Target"] = json!(v),
            "readonly" | "ro" => m["ReadOnly"] = json!(on(v)),
            "consistency" => m["Consistency"] = json!(v),
            "bind-propagation" => m["BindOptions"]["Propagation"] = json!(v),
            "volume-nocopy" => m["VolumeOptions"]["NoCopy"] = json!(on(v)),
            "volume-subpath" => m["VolumeOptions"]["Subpath"] = json!(v),
            "volume-driver" => m["VolumeOptions"]["DriverConfig"]["Name"] = json!(v),
            "volume-label" | "volume-opt" => {
                let (name, value) = v.split_once('=').unwrap_or((v, ""));
                let slot = if k == "volume-label" { &mut m["VolumeOptions"]["Labels"] } else { &mut m["VolumeOptions"]["DriverConfig"]["Options"] };
                slot[name] = json!(value);
            }
            "tmpfs-size" => m["TmpfsOptions"]["SizeBytes"] = json!(util::parse_bytes(v)?),
            "tmpfs-mode" => m["TmpfsOptions"]["Mode"] = json!(u32::from_str_radix(v, 8).map_err(|_| client_err(format!("invalid value for tmpfs-mode: {v}")))?),
            _ => return Err(client_err(format!("unexpected key '{k}' in '{kv}'"))),
        }
    }
    if m["Target"].is_null() {
        return Err(client_err("target is required"));
    }
    if m["Type"] == "bind" {
        m["Source"] = json!(absolute_source(text(&m["Source"]))?);
    }
    Ok(m)
}

fn device(spec: &str) -> Value {
    let parts: Vec<&str> = spec.split(':').collect();
    let mode = |s: &str| !s.is_empty() && s.chars().all(|c| "rwm".contains(c));
    let (inside, permissions) = match parts[1..] {
        [p] if mode(p) => (parts[0], p),
        [inside] => (inside, "rwm"),
        [inside, p, ..] => (inside, p),
        [] => (parts[0], "rwm"),
    };
    json!({"PathOnHost": parts[0], "PathInContainer": inside, "CgroupPermissions": permissions})
}

fn ulimit(spec: &str) -> Result<Value> {
    let bad = || client_err(format!("invalid ulimit argument: {spec}"));
    let (name, limits) = spec.split_once('=').ok_or_else(bad)?;
    let (soft, hard) = limits.split_once(':').unwrap_or((limits, limits));
    Ok(json!({"Name": name, "Soft": soft.parse::<i64>().map_err(|_| bad())?, "Hard": hard.parse::<i64>().map_err(|_| bad())?}))
}

fn security_option(spec: &str) -> Result<String> {
    match spec.strip_prefix("seccomp=").or_else(|| spec.strip_prefix("seccomp:")) {
        Some(p) if !matches!(p, "unconfined" | "builtin") => {
            let profile: Value = serde_json::from_slice(&std::fs::read(p).map_err(|e| client_err(format!("opening seccomp profile ({p}) failed: {e}")))?).map_err(|e| client_err(format!("compacting json for seccomp profile ({p}) failed: {e}")))?;
            Ok(format!("seccomp={profile}"))
        }
        _ => Ok(spec.to_string()),
    }
}

fn exposed(spec: &str) -> Result<Vec<String>> {
    Ok(crate::compose_load::parse_port_config(spec)?.iter().map(|p| format!("{}/{}", p["target"], text(&p["protocol"]))).collect())
}

fn create_body(a: &CreateArgs) -> Result<Value> {
    let o = create_opts(a)?;
    let s = &o.spec;
    let (mut ports, mut bindings) = (Map::new(), Map::new());
    for e in &a.expose {
        ports.extend(exposed(e)?.into_iter().map(|p| (p, json!({}))));
    }
    for spec in &a.publish {
        for p in crate::compose_load::parse_port_config(spec).map_err(|e| client_err(e.to_string()))? {
            let key = format!("{}/{}", p["target"], text(&p["protocol"]));
            ports.insert(key.clone(), json!({}));
            let list = bindings.entry(key).or_insert_with(|| json!([]));
            list.as_array_mut().expect("bindings are lists").push(json!({"HostIp": text(&p["host_ip"]), "HostPort": text(&p["published"])}));
        }
    }
    let (mut anonymous, mut binds) = (Map::new(), Vec::new());
    for v in &a.volume {
        match v.split_once(':') {
            None => {
                anonymous.insert(v.clone(), json!({}));
            }
            Some((source, rest)) => binds.push(format!("{}:{rest}", absolute_source(source)?)),
        }
    }
    let tmpfs: Map<String, Value> = a.tmpfs.iter().map(|t| t.split_once(':').unwrap_or((t, ""))).map(|(p, o)| (p.to_string(), json!(o))).collect();
    let nets: Vec<&String> = a.network.iter().collect();
    let mut endpoints = Map::new();
    for (i, n) in nets.iter().enumerate() {
        endpoints.insert(n.to_string(), if i == 0 { json!({"Aliases": a.network_alias, "MacAddress": s.mac_address, "IPAMConfig": {"IPv4Address": s.ip, "IPv6Address": s.ip6, "LinkLocalIPs": a.link_local_ip}}) } else { json!({}) });
    }
    if nets.is_empty() && !(s.mac_address.is_empty() && s.ip.is_empty() && s.ip6.is_empty() && a.network_alias.is_empty()) {
        endpoints.insert("default".into(), json!({"Aliases": a.network_alias, "MacAddress": s.mac_address, "IPAMConfig": {"IPv4Address": s.ip, "IPv6Address": s.ip6}}));
    }
    let security = a.security_opt.iter().map(|o| security_option(o)).collect::<Result<Vec<_>>>()?;
    let list_or_null = |v: &Vec<Value>| if v.is_empty() { Value::Null } else { json!(v) };
    Ok(json!({
        "Hostname": s.hostname, "Domainname": s.domainname, "User": a.user.as_deref().unwrap_or_default(),
        "AttachStdin": a.interactive && !a.detach, "AttachStdout": !a.detach, "AttachStderr": !a.detach,
        "Tty": s.tty, "OpenStdin": s.open_stdin, "StdinOnce": s.stdin_once,
        "Env": client_env(&a.env, &a.env_file)?, "Cmd": o.cmd, "Entrypoint": o.entrypoint.as_ref().map(|e| if e.is_empty() { vec![String::new()] } else { e.clone() }),
        "Image": s.image, "WorkingDir": a.workdir.as_deref().unwrap_or_default(), "Labels": s.labels,
        "ExposedPorts": ports, "Volumes": anonymous, "Healthcheck": s.healthcheck.as_ref().map(|h| h.to_json()),
        "StopSignal": s.stop_signal, "StopTimeout": s.stop_timeout,
        "HostConfig": {
            "Binds": binds, "Mounts": a.mount.iter().map(|m| mount(m)).collect::<Result<Vec<_>>>()?, "Tmpfs": tmpfs,
            "PortBindings": bindings, "PublishAllPorts": s.publish_all, "AutoRemove": s.auto_remove,
            "NetworkMode": nets.first().map_or("default", |n| n.as_str()),
            "RestartPolicy": restart_policy(a.restart.as_deref().unwrap_or("no"))?,
            "Memory": s.memory, "MemorySwap": s.memory_swap, "MemoryReservation": s.memory_reservation, "MemorySwappiness": o.memory_swappiness,
            "NanoCpus": s.nano_cpus, "CpuShares": s.cpu_shares, "CpuQuota": s.cpu_quota, "CpuPeriod": s.cpu_period, "CpusetCpus": s.cpuset_cpus, "CpusetMems": s.cpuset_mems,
            "BlkioWeight": s.blkio_weight, "BlkioWeightDevice": list_or_null(&s.blkio_weight_device),
            "BlkioDeviceReadBps": list_or_null(&s.blkio_read_bps), "BlkioDeviceWriteBps": list_or_null(&s.blkio_write_bps),
            "BlkioDeviceReadIOps": list_or_null(&s.blkio_read_iops), "BlkioDeviceWriteIOps": list_or_null(&s.blkio_write_iops),
            "PidsLimit": s.pids_limit, "OomScoreAdj": s.oom_score_adj, "OomKillDisable": a.oom_kill_disable, "Annotations": s.annotations,
            "Privileged": s.privileged, "CapAdd": s.cap_add, "CapDrop": s.cap_drop, "SecurityOpt": security, "ReadonlyRootfs": s.read_only,
            "ShmSize": s.shm_size, "ConsoleSize": s.console_size, "Init": if s.init { json!(true) } else { Value::Null },
            "Dns": s.dns, "DnsSearch": s.dns_search, "DnsOptions": s.dns_options, "ExtraHosts": s.extra_hosts, "GroupAdd": s.group_add,
            "IpcMode": s.ipc_mode, "PidMode": s.pid_mode, "UTSMode": s.uts_mode, "UsernsMode": a.userns.as_deref().unwrap_or_default(),
            "CgroupnsMode": s.cgroupns_mode, "CgroupParent": s.cgroup_parent, "Runtime": a.runtime.as_deref().unwrap_or_default(),
            "LogConfig": {"Type": s.log_driver, "Config": s.log_opts}, "VolumesFrom": s.volumes_from, "VolumeDriver": s.volume_driver, "Links": s.links,
            "Ulimits": a.ulimit.iter().map(|u| ulimit(u)).collect::<Result<Vec<_>>>()?, "Sysctls": s.sysctls,
            "Devices": a.device.iter().map(|d| device(d)).collect::<Vec<_>>(), "DeviceCgroupRules": s.device_cgroup_rules,
        },
        "NetworkingConfig": {"EndpointsConfig": endpoints},
    }))
}

fn start_failure(e: anyhow::Error) -> anyhow::Error {
    if status_of(&e).is_none() {
        return e;
    }
    let message = e.to_string();
    let missing = ["executable file not found", "no such file or directory", "system cannot find the file specified"].iter().any(|p| message.contains(p));
    let denied = message.contains(": permission denied") || message.contains("is a directory");
    e.context(runtime::ExitCodeHint(if missing { 127 } else if denied { 126 } else { 125 }))
}

fn run(a: CreateArgs, start: bool) -> Result<i32> {
    let body = create_body(&a)?;
    let image = text(&body["Image"]).to_string();
    let path = format!("/containers/create{}", query(&[("name", a.name.as_deref().unwrap_or_default()), ("platform", a.platform.as_deref().unwrap_or_default())]));
    let mut progress: Box<dyn Write> = if a.quiet { Box::new(std::io::sink()) } else { Box::new(std::io::stderr()) };
    if a.pull == "always" {
        remote::pull(&image, a.platform.as_deref(), false, &mut progress)?;
    }
    let created = match Api.post(&path, Some(&body)) {
        Err(e) if engine::not_found(&e) && a.pull != "never" && a.pull != "always" && e.to_string().contains("No such image") => {
            eprintln!("Unable to find image '{}' locally", if image.contains('@') || image.rsplit('/').next().is_some_and(|n| n.contains(':')) { image.clone() } else { format!("{image}:latest") });
            remote::pull(&image, a.platform.as_deref(), false, &mut progress)?;
            Api.post(&path, Some(&body))?
        }
        other => other?,
    };
    list(&created["Warnings"]).for_each(|w| eprintln!("WARNING: {}", text(w)));
    let id = text(&created["Id"]).to_string();
    if let Some(f) = &a.cidfile {
        std::fs::write(f, &id)?;
    }
    if !start {
        println!("{id}");
        return Ok(0);
    }
    if a.detach {
        Api.post(&format!("/containers/{id}/start"), None).map_err(start_failure)?;
        println!("{id}");
        return Ok(0);
    }
    remote::run_attached(&id, a.interactive, a.sig_proxy).map_err(start_failure)
}

pub(super) fn ps_row(c: &Value, no_trunc: bool) -> Value {
    let created = seconds(&c["Created"]);
    let command = text(&c["Command"]);
    let command = if !no_trunc && command.chars().count() > 20 { command.chars().take(19).chain(['…']).collect() } else { command.to_string() };
    let mut ports: Vec<&Value> = list(&c["Ports"]).collect();
    ports.sort_by_key(|p| (p["PrivatePort"].as_u64(), p["PublicPort"].as_u64(), text(&p["Type"]), text(&p["IP"])));
    let written = util::human_size(c["SizeRw"].as_u64().unwrap_or(0));
    let mounts: Vec<&Value> = list(&c["Mounts"]).collect();
    let mount_name = |m: &&Value| {
        let name = if m["Type"] == "volume" { text(&m["Name"]) } else { text(&m["Source"]) };
        if no_trunc || name.chars().count() <= 15 { name.to_string() } else { name.chars().take(14).chain(['…']).collect() }
    };
    json!({
        "ID": short(text(&c["Id"]), no_trunc),
        "Image": c["Image"], "Command": format!("\"{command}\""), "CreatedAt": go_time(created), "RunningFor": util::ago(created),
        "Ports": crate::compose::ports_text(&json!({"Ports": ports})), "Status": c["Status"], "State": c["State"],
        "Size": match c["SizeRootFs"].as_u64() { Some(total) => format!("{written} (virtual {})", util::human_size(total)), None => written },
        "Names": list(&c["Names"]).map(|n| text(n).trim_start_matches('/')).filter(|n| !n.contains('/')).collect::<Vec<_>>().join(","),
        "Labels": label_text(&c["Labels"]), "Mounts": mounts.iter().map(mount_name).collect::<Vec<_>>().join(","),
        "Networks": c["NetworkSettings"]["Networks"].as_object().map(|n| n.keys().cloned().collect::<Vec<_>>().join(",")).unwrap_or_default(),
        "LocalVolumes": mounts.iter().filter(|m| m["Type"] == "volume" && m["Driver"] == "local").count().to_string(),
    })
}

#[allow(clippy::too_many_arguments)]
fn ps(all: bool, quiet: bool, no_trunc: bool, last: Option<usize>, size: bool, filter: Vec<String>, fmt: Option<String>) -> Result<i32> {
    let limit = last.map(|n| n.to_string()).unwrap_or_default();
    let sized = size || fmt.as_deref().is_some_and(|f| f.contains(".Size"));
    let found = Api.get(&format!("/containers/json{}", query(&[("all", flag(all || last.is_some())), ("limit", &limit), ("size", flag(sized)), ("filters", &engine::filters(&filter)?)])))?;
    if quiet {
        list(&found).for_each(|c| println!("{}", short(text(&c["Id"]), no_trunc)));
        return Ok(0);
    }
    let rows: Vec<Value> = list(&found).map(|c| ps_row(c, no_trunc)).collect();
    show_ps(&rows, size, !filter.is_empty() || last == Some(0), all || last.is_some(), fmt.as_deref())
}

fn images(all: bool, quiet: bool, no_trunc: bool, digests: bool, mut filter: Vec<String>, fmt: Option<String>, repo: Option<String>) -> Result<i32> {
    let narrowed = repo.is_some() || !filter.is_empty();
    filter.extend(repo.iter().map(|r| format!("reference={r}")));
    let found = Api.get(&format!("/images/json{}", query(&[("all", flag(all)), ("filters", &engine::filters(&filter)?)])))?;
    let mut rows = Vec::new();
    for i in list(&found) {
        let created = seconds(&i["Created"]);
        let size = util::human_size(i["Size"].as_u64().unwrap_or(0));
        let digest_of = |repo: &str| list(&i["RepoDigests"]).filter_map(|d| text(d).split_once('@')).find(|(r, _)| *r == repo).map_or("<none>", |(_, d)| d).to_string();
        let mut names: Vec<(String, String)> = list(&i["RepoTags"]).filter_map(|t| text(t).rsplit_once(':')).map(|(r, t)| (r.to_string(), t.to_string())).collect();
        if names.is_empty() {
            let repo = list(&i["RepoDigests"]).filter_map(|d| text(d).split_once('@')).map(|(r, _)| r).next().unwrap_or("<none>");
            names.push((repo.to_string(), "<none>".into()));
        }
        for (r, t) in names {
            rows.push(json!({"Digest": digest_of(&r), "Repository": r, "Tag": t, "ID": short(text(&i["Id"]), no_trunc), "CreatedSince": if created == 0 { "N/A".into() } else { util::ago(created) }, "CreatedAt": go_time(created), "Size": size, "VirtualSize": size, "Containers": "N/A"}));
        }
    }
    show_images(rows, quiet, digests, narrowed, fmt)
}

fn inspect_any(names: Vec<String>, fmt: Option<String>, kind: Option<String>, size: bool) -> Result<i32> {
    let kinds = ["container", "image", "network", "volume", "service", "task", "node", "secret", "config", "plugin"];
    let path = |k: &str, n: &str| match k {
        "container" => format!("/containers/{n}/json{}", query(&[("size", flag(size))])),
        "image" => format!("/images/{n}/json"),
        "plugin" => format!("/plugins/{n}/json"),
        other => format!("/{other}s/{n}"),
    };
    if let Some(k) = kind.as_deref().filter(|k| !kinds.contains(k)) {
        return Err(client_err(format!("{k:?} is not a valid value for --type")));
    }
    let (mut out, mut code) = (Vec::new(), 0);
    for n in &names {
        let mut found = None;
        for k in kinds.iter().filter(|k| kind.as_deref().is_none_or(|want| want == **k)) {
            match Api.get(&path(k, &enc(n))) {
                Ok(v) => {
                    found = Some(v);
                    break;
                }
                Err(e) if matches!(status_of(&e), Some(404)) || (kind.is_none() && matches!(status_of(&e), Some(400 | 406 | 500 | 501 | 503))) => {}
                Err(e) => return Err(e),
            }
        }
        match found {
            Some(v) => out.push(v),
            None => {
                eprintln!("Error: No such {}: {n}", kind.as_deref().unwrap_or("object"));
                code = 1;
            }
        }
    }
    print_inspect(&out, fmt.as_deref())?;
    Ok(code)
}

fn version(fmt: Option<String>) -> Result<i32> {
    let server = Api.get("/version");
    let v = json!({"Client": client_version(), "Server": server.as_ref().ok()});
    if let Some(f) = fmt {
        println!("{}", if f == "json" { v.to_string() } else { format::Template::new(&f)?.render(&v)? });
        return server.map(|_| 0);
    }
    print_client_version();
    let s = server?;
    println!("Server: {}", text(&s["Platform"]["Name"]));
    let line = |k: &str, v: String| println!("  {:<17} {v}", format!("{k}:"));
    println!(" Engine:");
    line("Version", text(&s["Version"]).into());
    line("API version", format!("{} (minimum version {})", text(&s["ApiVersion"]), text(&s["MinAPIVersion"])));
    line("Go version", text(&s["GoVersion"]).into());
    line("Git commit", text(&s["GitCommit"]).into());
    line("Built", text(&s["BuildTime"]).into());
    line("OS/Arch", format!("{}/{}", text(&s["Os"]), text(&s["Arch"])));
    line("Experimental", s["Experimental"].as_bool().unwrap_or(false).to_string());
    for c in list(&s["Components"]).filter(|c| c["Name"] != "Engine") {
        println!(" {}:", text(&c["Name"]));
        line("Version", text(&c["Version"]).into());
        if let Some(commit) = c["Details"]["GitCommit"].as_str() {
            line("GitCommit", commit.into());
        }
    }
    Ok(0)
}

fn info(fmt: Option<String>) -> Result<i32> {
    let v = Api.get("/info");
    if let Some(f) = fmt {
        let v = v?;
        println!("{}", if f == "json" { v.to_string() } else { format::Template::new(&f)?.render(&v)? });
        return Ok(0);
    }
    println!("Client:\n Version:    {}\n Context:    {}\n\nServer:", VERSION, engine::context_name());
    let v = v?;
    let show = |label: &str, value: &Value| {
        if !value.is_null() {
            println!(" {label}: {}", format::to_text(value));
        }
    };
    show("Containers", &v["Containers"]);
    println!("  Running: {}\n  Paused: {}\n  Stopped: {}", v["ContainersRunning"], v["ContainersPaused"], v["ContainersStopped"]);
    show("Images", &v["Images"]);
    show("Server Version", &v["ServerVersion"]);
    show("Storage Driver", &v["Driver"]);
    for pair in list(&v["DriverStatus"]) {
        println!("  {}: {}", text(&pair[0]), text(&pair[1]));
    }
    show("Logging Driver", &v["LoggingDriver"]);
    show("Cgroup Driver", &v["CgroupDriver"]);
    show("Cgroup Version", &v["CgroupVersion"]);
    println!(" Plugins:");
    for k in ["Volume", "Network", "Authorization", "Log"] {
        let names: Vec<&str> = list(&v["Plugins"][k]).map(text).collect();
        if !names.is_empty() {
            println!("  {k}: {}", names.join(" "));
        }
    }
    show("Swarm", &v["Swarm"]["LocalNodeState"]);
    if v["Swarm"]["LocalNodeState"] == "active" {
        println!("  NodeID: {}\n  Is Manager: {}\n  Node Address: {}", text(&v["Swarm"]["NodeID"]), v["Swarm"]["ControlAvailable"], text(&v["Swarm"]["NodeAddr"]));
    }
    println!(" Runtimes: {}", v["Runtimes"].as_object().map(|r| r.keys().cloned().collect::<Vec<_>>().join(" ")).unwrap_or_default());
    show("Default Runtime", &v["DefaultRuntime"]);
    show("Init Binary", &v["InitBinary"]);
    println!(" Security Options:");
    for o in list(&v["SecurityOptions"]) {
        for (i, part) in text(o).split(',').enumerate() {
            let (key, value) = part.split_once('=').unwrap_or(("", part));
            if i == 0 { println!("  {value}") } else { println!("   {key}: {value}") }
        }
    }
    for (label, key) in [("Kernel Version", "KernelVersion"), ("Operating System", "OperatingSystem"), ("OSType", "OSType"), ("Architecture", "Architecture"), ("CPUs", "NCPU")] {
        show(label, &v[key]);
    }
    println!(" Total Memory: {}", util::human_bytes_binary(v["MemTotal"].as_u64().unwrap_or(0)));
    for (label, key) in [("Name", "Name"), ("ID", "ID"), ("Docker Root Dir", "DockerRootDir"), ("Debug Mode", "Debug"), ("Experimental", "ExperimentalBuild"), ("Live Restore Enabled", "LiveRestoreEnabled")] {
        show(label, &v[key]);
    }
    list(&v["Warnings"]).for_each(|w| eprintln!("{}", text(w)));
    Ok(0)
}

fn port_list(name: &str, port: Option<String>) -> Result<i32> {
    let c = container(name)?;
    let want = port.as_ref().map(|p| if p.contains('/') { p.clone() } else { format!("{p}/tcp") });
    let mut shown = false;
    for (key, hosts) in c["NetworkSettings"]["Ports"].as_object().into_iter().flatten() {
        if want.as_ref().is_some_and(|w| w != key) {
            continue;
        }
        for h in list(hosts) {
            let address = format!("{}:{}", container::bracket_ip(text(&h["HostIp"])), text(&h["HostPort"]));
            println!("{}", if want.is_some() { address } else { format!("{key} -> {address}") });
            shown = true;
        }
    }
    if let (Some(w), false) = (want, shown) {
        return Err(client_err(format!("no public port '{w}' published for {name}")));
    }
    Ok(0)
}

fn import(changes: &[String], message: Option<&str>, file: &str, reference: Option<&str>) -> Result<i32> {
    let url = file.starts_with("http://") || file.starts_with("https://");
    let (repo, tag) = split_repo(reference);
    let mut q = vec![("fromSrc", if url { file } else { "-" }), ("repo", repo), ("tag", tag), ("message", message.unwrap_or_default())];
    q.extend(changes.iter().map(|c| ("changes", c.as_str())));
    let resp = Api.upload("POST", &format!("/images/create{}", query(&q)), &[], |out| {
        match file {
            _ if url => 0,
            "-" => std::io::copy(&mut std::io::stdin().lock(), out)?,
            path => std::io::copy(&mut std::fs::File::open(path).with_context(|| format!("open {path}"))?, out)?,
        };
        Ok(())
    })?;
    remote::progress(resp.checked()?.body, &mut std::io::stdout())?;
    Ok(0)
}

fn checkpoint(c: CheckpointCmd) -> Result<i32> {
    let base = |name: &str| format!("/containers/{}/checkpoints", enc(name));
    match c {
        CheckpointCmd::Create { leave_running, checkpoint_dir, container, checkpoint } => {
            Api.post(&base(&container), Some(&json!({"CheckpointID": checkpoint, "CheckpointDir": checkpoint_dir.unwrap_or_default(), "Exit": !leave_running})))?;
            println!("{checkpoint}");
        }
        CheckpointCmd::Ls { checkpoint_dir, container } => {
            let found = Api.get(&format!("{}{}", base(&container), query(&[("dir", checkpoint_dir.as_deref().unwrap_or_default())])))?;
            let rows: Vec<Vec<String>> = std::iter::once(vec!["CHECKPOINT NAME".to_string()]).chain(list(&found).map(|c| vec![text(&c["Name"]).to_string()])).collect();
            print!("{}", format::tabwrite(&rows));
        }
        CheckpointCmd::Rm { checkpoint_dir, container, checkpoint } => {
            Api.delete(&format!("{}/{}{}", base(&container), enc(&checkpoint), query(&[("dir", checkpoint_dir.as_deref().unwrap_or_default())])))?;
        }
    }
    Ok(0)
}

fn plugin(cmd: PluginCmd) -> Result<i32> {
    match cmd {
        PluginCmd::Install { grant, alias, disable, remote: reference, settings } => {
            let (key, auth) = engine::registry_auth(&reference)?;
            let headers = [(key, auth.as_str())];
            let full = crate::reference::Reference::parse(&reference)?.full_string();
            let privileges = Api::decode(Api.send_with("GET", &format!("/plugins/privileges{}", query(&[("remote", &full)])), &headers, None)?)?;
            if !grant && list(&privileges).next().is_some() && !grant_privileges(&reference, &privileges)? {
                bail!("plugin privileges have not been granted");
            }
            let name = alias.unwrap_or_else(|| reference.clone());
            let resp = Api.send_with("POST", &format!("/plugins/pull{}", query(&[("remote", &full), ("name", &name)])), &headers, Some(&privileges))?;
            remote::progress(resp.checked()?.body, &mut std::io::stdout())?;
            if !settings.is_empty() {
                Api.post(&format!("/plugins/{}/set", enc(&name)), Some(&json!(settings)))?;
            }
            if !disable {
                Api.post(&format!("/plugins/{}/enable?timeout=30", enc(&name)), None)?;
            }
            println!("Installed plugin {reference}");
            Ok(0)
        }
        PluginCmd::Create { name, context } => {
            let dir = std::path::PathBuf::from(&context);
            let resp = Api.upload("POST", &format!("/plugins/create{}", query(&[("name", &name)])), &[], |out| {
                let mut b = tar::Builder::new(out);
                b.follow_symlinks(false);
                b.append_dir_all(".", &dir).with_context(|| format!("read {context}"))?;
                b.finish()?;
                Ok(())
            })?;
            Api::decode(resp)?;
            println!("{name}");
            Ok(0)
        }
        PluginCmd::Enable { timeout, name } => act(&[name], "POST", |n| format!("/plugins/{n}/enable?timeout={timeout}")),
        PluginCmd::Disable { force, name } => act(&[name], "POST", |n| format!("/plugins/{n}/disable{}", query(&[("force", flag(force))]))),
        PluginCmd::Rm { force, names } => act(&names, "DELETE", |n| format!("/plugins/{n}{}", query(&[("force", flag(force))]))),
        PluginCmd::Ls { quiet, no_trunc, format, filter } => {
            let found = Api.get(&format!("/plugins{}", query(&[("filters", &engine::filters(&filter)?)])))?;
            let rows = list(&found)
                .map(|p| json!({"ID": short(text(&p["Id"]), no_trunc), "Name": p["Name"], "Description": p["Config"]["Description"], "Enabled": p["Enabled"].to_string(), "PluginReference": p["PluginReference"]}))
                .collect();
            show_plugins(rows, quiet, format)
        }
        PluginCmd::Inspect { format, names } => inspect_each(&names, format.as_deref(), |n| format!("/plugins/{n}/json")),
        PluginCmd::Set { name, settings } => Api.post(&format!("/plugins/{}/set", enc(&name)), Some(&json!(settings))).map(|_| 0),
        PluginCmd::Push { name } => {
            let (key, auth) = engine::registry_auth(&name)?;
            let resp = Api.send_with("POST", &format!("/plugins/{}/push", enc(&name)), &[(key, &auth)], None)?;
            remote::progress(resp.checked()?.body, &mut std::io::stdout())?;
            Ok(0)
        }
    }
}

fn network_command(cmd: NetworkCmd) -> Result<i32> {
    match cmd {
        NetworkCmd::Create { driver, subnet, gateway, internal, ipv6, ipam_driver, label, opt, attachable, ingress, name } => {
            let pools: Vec<Value> = (0..subnet.len().max(gateway.len()))
                .map(|i| {
                    let mut pool = Map::new();
                    subnet.get(i).map(|s| pool.insert("Subnet".into(), json!(s)));
                    gateway.get(i).map(|g| pool.insert("Gateway".into(), json!(g)));
                    Value::Object(pool)
                })
                .collect();
            let mut body = json!({"Name": name, "Driver": driver, "Internal": internal, "Attachable": attachable, "Ingress": ingress, "Labels": parse_labels(&label), "Options": parse_labels(&opt), "IPAM": {"Driver": ipam_driver.unwrap_or_else(|| "default".into()), "Config": pools}});
            if ipv6 {
                body["EnableIPv6"] = json!(true);
            }
            println!("{}", text(&Api.post("/networks/create", Some(&body))?["Id"]));
            Ok(0)
        }
        NetworkCmd::Ls { quiet, format, filter, no_trunc } => {
            let found = Api.get(&format!("/networks{}", query(&[("filters", &engine::filters(&filter)?)])))?;
            let mut rows: Vec<Value> = list(&found)
                .map(|n| json!({"ID": short(text(&n["Id"]), no_trunc), "Name": n["Name"], "Driver": n["Driver"], "Scope": n["Scope"], "IPv6": n["EnableIPv6"].to_string(), "Internal": n["Internal"].to_string(), "CreatedAt": n["Created"], "Labels": label_text(&n["Labels"])}))
                .collect();
            rows.sort_by(|a, b| text(&a["Name"]).cmp(text(&b["Name"])));
            show_networks(rows, quiet, format)
        }
        NetworkCmd::Rm { force, names } => remove(&names, force, |n| format!("/networks/{n}")),
        NetworkCmd::Inspect { format, names } => inspect_each(&names, format.as_deref(), |n| format!("/networks/{n}")),
        NetworkCmd::Connect { alias, ip, ip6, network, container } => {
            let body = json!({"Container": container, "EndpointConfig": {"Aliases": alias, "IPAMConfig": {"IPv4Address": ip.unwrap_or_default(), "IPv6Address": ip6.unwrap_or_default()}}});
            Api.post(&format!("/networks/{}/connect", enc(&network)), Some(&body)).map(|_| 0)
        }
        NetworkCmd::Disconnect { force, network, container } => Api.post(&format!("/networks/{}/disconnect", enc(&network)), Some(&json!({"Container": container, "Force": force}))).map(|_| 0),
        NetworkCmd::Prune { force, filter } => {
            if confirm(force, "This will remove all custom networks not used by at least one container.")? {
                prune("/networks/prune", &filter, &[], "NetworksDeleted", "Deleted Networks:")?;
            }
            Ok(0)
        }
    }
}

fn volume(cmd: VolumeCmd) -> Result<i32> {
    match cmd {
        VolumeCmd::Create { driver, label, opt, name_flag, name } => {
            let body = json!({"Name": name.or(name_flag).unwrap_or_default(), "Driver": driver, "DriverOpts": parse_labels(&opt), "Labels": parse_labels(&label)});
            println!("{}", text(&Api.post("/volumes/create", Some(&body))?["Name"]));
            Ok(0)
        }
        VolumeCmd::Ls { quiet, format, filter } => {
            let found = Api.get(&format!("/volumes{}", query(&[("filters", &engine::filters(&filter)?)])))?;
            let mut rows: Vec<Value> = list(&found["Volumes"])
                .map(|v| format::volume_row(text(&v["Name"]), text(&v["Driver"]), text(&v["Mountpoint"]), text(&v["Scope"]), v["Labels"].as_object().into_iter().flatten().map(|(k, x)| (k.as_str(), text(x)))))
                .collect();
            rows.sort_by(|a, b| text(&a["Name"]).cmp(text(&b["Name"])));
            show_volumes(rows, quiet, filter.is_empty(), format)
        }
        VolumeCmd::Rm { force, names } => act(&names, "DELETE", |n| format!("/volumes/{n}{}", query(&[("force", flag(force))]))),
        VolumeCmd::Inspect { format, names } => inspect_each(&names, format.as_deref(), |n| format!("/volumes/{n}")),
        VolumeCmd::Prune { force, all, mut filter } => {
            if !confirm(force, if all { "This will remove all local volumes not used by at least one container." } else { "This will remove anonymous local volumes not used by at least one container." })? {
                return Ok(0);
            }
            if all {
                filter.push("all=true".into());
            }
            reclaimed(prune("/volumes/prune", &filter, &[], "VolumesDeleted", "Deleted Volumes:")?)
        }
    }
}

fn prune(path: &str, filter: &[String], extra: &[(&str, &str)], key: &str, title: &str) -> Result<u64> {
    let filters = engine::filters(filter)?;
    let r = Api.post(&format!("{path}{}", query(&[&[("filters", filters.as_str())], extra].concat())), None)?;
    let names: Vec<&str> = list(&r[key]).map(text).collect();
    if !names.is_empty() {
        println!("{title}\n{}\n", names.join("\n"));
    }
    Ok(r["SpaceReclaimed"].as_u64().unwrap_or(0))
}

fn prune_images(all: bool, filter: &[String]) -> Result<u64> {
    let filter = [filter, &[format!("dangling={}", !all)]].concat();
    let r = Api.post(&format!("/images/prune{}", query(&[("filters", &engine::filters(&filter)?)])), None)?;
    let lines: Vec<String> = list(&r["ImagesDeleted"]).filter_map(|e| e["Untagged"].as_str().map(|t| format!("untagged: {t}")).or_else(|| e["Deleted"].as_str().map(|d| format!("deleted: {d}")))).collect();
    if !lines.is_empty() {
        println!("Deleted Images:\n{}\n", lines.join("\n"));
    }
    Ok(r["SpaceReclaimed"].as_u64().unwrap_or(0))
}

fn reclaimed(bytes: u64) -> Result<i32> {
    println!("Total reclaimed space: {}", util::human_size_prec(bytes, 4));
    Ok(0)
}

fn system(cmd: SystemCmd) -> Result<i32> {
    match cmd {
        SystemCmd::Prune { all, force, volumes, filter } => {
            let mut parts = vec!["all stopped containers", "all networks not used by at least one container"];
            if volumes {
                parts.push("all anonymous volumes not used by at least one container");
            }
            parts.push(if all { "all images without at least one container associated to them" } else { "all dangling images" });
            parts.push(if all { "all build cache" } else { "unused build cache" });
            if !confirm(force, &format!("This will remove:\n  - {}\n", parts.join("\n  - ")))? {
                return Ok(0);
            }
            super::check_system_prune(volumes, &crate::filters::Filters::from_cli(&filter)?)?;
            let mut freed = prune("/containers/prune", &filter, &[], "ContainersDeleted", "Deleted Containers:")?;
            prune("/networks/prune", &filter, &[], "NetworksDeleted", "Deleted Networks:")?;
            if volumes {
                freed += prune("/volumes/prune", &filter, &[], "VolumesDeleted", "Deleted Volumes:")?;
            }
            freed += prune_images(all, &filter)?;
            let until: Vec<String> = filter.iter().filter(|f| f.starts_with("until=")).cloned().collect();
            freed += prune("/build/prune", &until, &[("all", flag(all))], "CachesDeleted", "Deleted build cache objects:")?;
            reclaimed(freed)
        }
        SystemCmd::Df { verbose, format } => show_df(&Api.get("/system/df")?, verbose, format.as_deref()),
        SystemCmd::Info { format } => info(format),
        SystemCmd::Events { since, until, filter, format } => dispatch(Cmd::Events { since, until, filter, format }),
        SystemCmd::Service { .. } => Err(client_err("system service serves fast-docker's own engine; it takes no --host or --context")),
    }
}

fn builder(cmd: BuilderCmd) -> Result<i32> {
    match cmd {
        BuilderCmd::Prune { all, force, filter, keep_storage } => {
            if !confirm(force, if all { "This will remove all build cache." } else { "This will remove all dangling build cache." })? {
                return Ok(0);
            }
            let keep = keep_storage.as_deref().map(util::parse_bytes).transpose()?.map(|n| n.to_string()).unwrap_or_default();
            reclaimed(prune("/build/prune", &filter, &[("all", flag(all)), ("keep-storage", &keep), ("reserved-space", &keep)], "CachesDeleted", "Deleted build cache objects:")?)
        }
        BuilderCmd::Du { verbose, filter } => {
            let selected = crate::build::CachePrune::from_filters(&filters::Filters::from_cli(&filter)?, 0)?;
            let df = Api.get("/system/df?type=build-cache")?;
            show_cache(list(&df["BuildCache"]).filter(|r| selected.matches(r)).cloned().collect(), verbose)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(line: &str) -> Value {
        let args = std::iter::once("fast-docker").chain(line.split_whitespace());
        match Cli::try_parse_from(args).unwrap().cmd {
            Cmd::Run(a) | Cmd::Create(a) => create_body(&a).unwrap(),
            _ => panic!("not a create command"),
        }
    }

    #[test]
    fn create_requests_survive_the_api() {
        let line = "run -d --name n -e A=1 -v /h:/c:ro -v /anon -p 127.0.0.1:8080:80 --expose 53/udp --tmpfs /t:size=1m --ulimit nofile=1:2 --device /dev/null:/dev/x --memory 64m --restart on-failure:3 --cap-add net_admin --label a=b --network net1 --network-alias al --ip 10.0.0.9 --sysctl net.x=1 -w /w -u 1 --entrypoint sh --health-cmd true alpine -c hi";
        let b = body(line);
        let o = crate::api::create_opts_from_api(Some("n"), &b, None).unwrap();
        assert_eq!(o.env, ["A=1"]);
        assert_eq!(o.volumes, ["/h:/c:ro", "/anon"]);
        assert_eq!(o.publish, ["127.0.0.1:8080:80/tcp"]);
        assert_eq!(o.expose, ["53/udp", "80/tcp"]);
        assert_eq!(o.tmpfs, ["/t:size=1m"]);
        assert_eq!((o.cmd, o.entrypoint), (Some(vec!["-c".into(), "hi".into()]), Some(vec!["sh".into()])));
        assert_eq!((o.workdir.as_deref(), o.user.as_deref()), (Some("/w"), Some("1")));
        let s = o.spec;
        assert_eq!((s.memory, s.restart_policy.as_str(), s.restart_max), (64 << 20, "on-failure", 3));
        assert_eq!((s.network.as_str(), s.ip.as_str()), ("net1", "10.0.0.9"));
        assert_eq!((s.network_aliases, s.cap_add, s.ulimits), (vec!["al".to_string()], vec!["CAP_NET_ADMIN".to_string()], vec!["nofile=1:2".to_string()]));
        assert_eq!(s.labels.get("a").map(String::as_str), Some("b"));
        assert_eq!(s.healthcheck.unwrap().test, ["CMD-SHELL", "true"]);
        assert_eq!((b["AttachStdout"].clone(), b["HostConfig"]["AutoRemove"].clone()), (json!(false), json!(false)));
    }

    #[test]
    fn mounts_devices_and_limits() {
        assert_eq!(mount("type=volume,src=v,dst=/d,readonly,volume-opt=o=bind,volume-nocopy").unwrap(), json!({"Type": "volume", "Source": "v", "Target": "/d", "ReadOnly": true, "VolumeOptions": {"NoCopy": true, "DriverConfig": {"Options": {"o": "bind"}}}}));
        assert_eq!(mount("type=tmpfs,dst=/d,tmpfs-mode=1770,tmpfs-size=1m").unwrap()["TmpfsOptions"], json!({"Mode": 0o1770, "SizeBytes": 1 << 20}));
        assert!(mount("type=bind,src=/a").is_err() && mount("bogus=1,dst=/x").is_err());
        assert_eq!(device("/dev/a:rw"), json!({"PathOnHost": "/dev/a", "PathInContainer": "/dev/a", "CgroupPermissions": "rw"}));
        assert_eq!(device("/dev/a:/dev/b"), json!({"PathOnHost": "/dev/a", "PathInContainer": "/dev/b", "CgroupPermissions": "rwm"}));
        assert_eq!(ulimit("nproc=5").unwrap(), json!({"Name": "nproc", "Soft": 5, "Hard": 5}));
        assert!(ulimit("nproc").is_err());
    }

    #[test]
    fn start_errors_choose_the_exit_code() {
        let code = |m: &str| runtime::exit_code_of(&start_failure(engine::ApiError { status: 400, message: m.into() }.into()));
        assert_eq!(code("exec: \"nope\": executable file not found in $PATH"), 127);
        assert_eq!(code("exec /etc: permission denied: permission denied"), 126);
        assert_eq!(code("port is already allocated"), 125);
    }

    #[test]
    fn listing_rows() {
        let r = ps_row(&json!({"Id": "0123456789abcdef", "Names": ["/web", "/other/link"], "Image": "alpine", "Command": "sleep 1000000000000000000", "Created": 1, "Ports": [{"IP": "::", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"}, {"PrivatePort": 53, "Type": "udp"}], "State": "running", "Status": "Up", "Labels": {"b": "2", "a": "1"}, "Mounts": [{"Type": "volume", "Name": "v", "Driver": "local"}], "NetworkSettings": {"Networks": {"bridge": {}}}}), false);
        assert_eq!((text(&r["ID"]), text(&r["Names"]), text(&r["Command"])), ("0123456789ab", "web", "\"sleep 1000000000000…\""));
        assert_eq!(text(&r["Ports"]), "53/udp, [::]:8080->80/tcp");
        assert_eq!((text(&r["Labels"]), text(&r["LocalVolumes"]), text(&r["Networks"])), ("a=1,b=2", "1", "bridge"));
    }
}
