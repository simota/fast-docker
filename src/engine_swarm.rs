use crate::engine::{self, enc, query, Api};
use crate::{network, swarm};
use anyhow::Result;
use serde_json::{json, Value};
use std::io::Write;

pub use crate::swarm::{Filters, LogOpts};

fn list(path: &str, f: &Filters, extra: &[(&str, &str)]) -> Result<Vec<Value>> {
    let filters = if f.is_empty() { String::new() } else { json!(f).to_string() };
    let pairs = [&[("filters", filters.as_str())], extra].concat();
    Ok(Api.get(&format!("{path}{}", query(&pairs)))?.as_array().cloned().unwrap_or_default())
}

fn versioned(path: &str, version: Option<u64>, extra: &[(&str, &str)]) -> String {
    let version = version.map(|v| v.to_string()).unwrap_or_default();
    format!("{path}{}", query(&[&[("version", version.as_str())], extra].concat()))
}

fn flag(on: bool) -> &'static str {
    if on { "true" } else { "" }
}

fn auth(spec: &Value) -> Result<Vec<(&'static str, String)>> {
    let image = spec["TaskTemplate"]["ContainerSpec"]["Image"].as_str().unwrap_or_default();
    Ok(if image.is_empty() { Vec::new() } else { vec![engine::registry_auth(image)?] })
}

fn post_spec(path: &str, spec: &Value) -> Result<Value> {
    let headers = auth(spec)?;
    let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    Api::decode(Api.send_with("POST", path, &headers, Some(spec))?)
}

pub fn info_json() -> Result<Value> {
    if engine::remote().is_none() {
        return Ok(swarm::info_json());
    }
    Ok(Api.get("/info")?["Swarm"].clone())
}

pub fn inspect() -> Result<Value> {
    if engine::remote().is_none() {
        return swarm::inspect();
    }
    Api.get("/swarm")
}

pub fn init(req: &Value) -> Result<String> {
    if engine::remote().is_none() {
        return swarm::init(req);
    }
    Ok(Api.post("/swarm/init", Some(req))?.as_str().unwrap_or_default().to_string())
}

pub fn join(req: &Value) -> Result<String> {
    if engine::remote().is_none() {
        return swarm::join(req);
    }
    Api.post("/swarm/join", Some(req))?;
    Ok(if info_json()?["ControlAvailable"] == true { "manager" } else { "worker" }.into())
}

pub fn leave(force: bool) -> Result<()> {
    if engine::remote().is_none() {
        return swarm::leave(force);
    }
    Api.post(&format!("/swarm/leave{}", query(&[("force", flag(force))])), None).map(drop)
}

pub fn update(version: Option<u64>, spec: &Value, worker: bool, manager: bool, unlock: bool) -> Result<()> {
    if engine::remote().is_none() {
        return swarm::update(version, spec, worker, manager, unlock);
    }
    let path = versioned("/swarm/update", version, &[("rotateWorkerToken", flag(worker)), ("rotateManagerToken", flag(manager)), ("rotateManagerUnlockKey", flag(unlock))]);
    Api.post(&path, Some(spec)).map(drop)
}

pub fn unlock_key() -> Result<Value> {
    if engine::remote().is_none() {
        return swarm::unlock_key();
    }
    Api.get("/swarm/unlockkey")
}

pub fn unlock(key: &str) -> Result<()> {
    if engine::remote().is_none() {
        return swarm::unlock(key);
    }
    Api.post("/swarm/unlock", Some(&json!({"UnlockKey": key}))).map(drop)
}

pub fn nodes(f: &Filters) -> Result<Vec<Value>> {
    if engine::remote().is_none() {
        return swarm::nodes(f);
    }
    list("/nodes", f, &[])
}

pub fn node(id: &str) -> Result<Value> {
    if engine::remote().is_none() {
        return swarm::node(id);
    }
    let id = if id == "self" { info_json()?["NodeID"].as_str().unwrap_or_default().to_string() } else { id.to_string() };
    Api.get(&format!("/nodes/{}", enc(&id)))
}

pub fn node_update(id: &str, version: Option<u64>, spec: &Value) -> Result<()> {
    if engine::remote().is_none() {
        return swarm::node_update(id, version, spec);
    }
    let id = node(id)?["ID"].as_str().unwrap_or_default().to_string();
    Api.post(&versioned(&format!("/nodes/{}/update", enc(&id)), version, &[]), Some(spec)).map(drop)
}

pub fn node_remove(id: &str, force: bool) -> Result<()> {
    if engine::remote().is_none() {
        return swarm::node_remove(id, force);
    }
    Api.delete(&format!("/nodes/{}{}", enc(id), query(&[("force", flag(force))]))).map(drop)
}

pub fn services(f: &Filters, status: bool) -> Result<Vec<Value>> {
    if engine::remote().is_none() {
        return swarm::services(f, status);
    }
    list("/services", f, &[("status", flag(status))])
}

pub fn service(key: &str) -> Result<Value> {
    if engine::remote().is_none() {
        return swarm::service(key);
    }
    Api.get(&format!("/services/{}", enc(key)))
}

pub fn service_create(spec: &Value) -> Result<Value> {
    if engine::remote().is_none() {
        return swarm::service_create(spec);
    }
    post_spec("/services/create", spec)
}

pub fn service_update(key: &str, version: Option<u64>, spec: &Value, rollback: bool) -> Result<Value> {
    if engine::remote().is_none() {
        return swarm::service_update(key, version, spec, rollback);
    }
    if rollback {
        let current = service(key)?["Spec"].clone();
        return post_spec(&versioned(&format!("/services/{}/update", enc(key)), version, &[("rollback", "previous")]), &current);
    }
    post_spec(&versioned(&format!("/services/{}/update", enc(key)), version, &[]), spec)
}

pub fn service_remove(key: &str) -> Result<()> {
    if engine::remote().is_none() {
        return swarm::service_remove(key);
    }
    Api.delete(&format!("/services/{}", enc(key))).map(drop)
}

pub fn tasks(f: &Filters) -> Result<Vec<Value>> {
    if engine::remote().is_none() {
        return swarm::tasks(f);
    }
    list("/tasks", f, &[])
}

pub fn task(key: &str) -> Result<Value> {
    if engine::remote().is_none() {
        return swarm::task(key);
    }
    Api.get(&format!("/tasks/{}", enc(key)))
}

pub fn secrets(kind: &str, f: &Filters) -> Result<Vec<Value>> {
    if engine::remote().is_none() {
        return swarm::secrets(kind, f);
    }
    list(&format!("/{kind}"), f, &[])
}

pub fn secret(kind: &str, key: &str) -> Result<Value> {
    if engine::remote().is_none() {
        return swarm::secret(kind, key);
    }
    Api.get(&format!("/{kind}/{}", enc(key)))
}

pub fn secret_create(kind: &str, spec: &Value) -> Result<Value> {
    if engine::remote().is_none() {
        return swarm::secret_create(kind, spec);
    }
    Api.post(&format!("/{kind}/create"), Some(spec))
}

pub fn secret_update(kind: &str, key: &str, version: Option<u64>, spec: &Value) -> Result<()> {
    if engine::remote().is_none() {
        return swarm::secret_update(kind, key, version, spec);
    }
    Api.post(&versioned(&format!("/{kind}/{}/update", enc(key)), version, &[]), Some(spec)).map(drop)
}

pub fn secret_remove(kind: &str, key: &str) -> Result<()> {
    if engine::remote().is_none() {
        return swarm::secret_remove(kind, key);
    }
    Api.delete(&format!("/{kind}/{}", enc(key))).map(drop)
}

pub fn logs(key: &str, is_task: bool, o: &LogOpts, out: &mut (dyn Write + Send)) -> Result<()> {
    if engine::remote().is_none() {
        return swarm::logs(key, is_task, o, out);
    }
    let tail = o.tail.map(|n| n.to_string()).unwrap_or_default();
    let kind = if is_task { "tasks" } else { "services" };
    let flags = [("follow", flag(o.follow)), ("timestamps", flag(o.timestamps)), ("details", flag(o.details)), ("stdout", flag(o.stdout)), ("stderr", flag(o.stderr)), ("tail", tail.as_str())];
    let mut resp = Api.send("GET", &format!("/{kind}/{}/logs{}", enc(key), query(&flags)), None)?.checked()?;
    std::io::copy(&mut resp.body, out)?;
    Ok(())
}

pub fn network_exists(name: &str) -> Result<bool> {
    if engine::remote().is_none() {
        return Ok(network::find(name).is_ok());
    }
    match Api.get(&format!("/networks/{}", enc(name))) {
        Ok(_) => Ok(true),
        Err(e) if engine::not_found(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn network_create(name: &str, n: network::CreateNet) -> Result<()> {
    if engine::remote().is_none() {
        return network::create(name, n).map(drop);
    }
    let pools: Vec<Value> = n.subnets.iter().map(|s| json!({"Subnet": s})).collect();
    let body = json!({"Name": name, "Driver": n.driver, "Labels": n.labels, "Options": n.options, "Attachable": n.attachable, "Internal": n.internal, "IPAM": {"Driver": "default", "Config": pools}});
    Api.post("/networks/create", Some(&body)).map(drop)
}

pub fn network_remove(name: &str) -> Result<()> {
    if engine::remote().is_none() {
        return network::remove(name);
    }
    Api.delete(&format!("/networks/{}", enc(name))).map(drop)
}

pub fn networks_labelled(key: &str, value: &str) -> Result<Vec<String>> {
    if engine::remote().is_none() {
        return Ok(network::list()?.into_iter().filter(|n| n.labels.get(key).is_some_and(|v| v == value)).map(|n| n.name).collect());
    }
    let f = Filters::from([("label".to_string(), vec![format!("{key}={value}")])]);
    Ok(list("/networks", &f, &[])?.iter().filter_map(|n| n["Name"].as_str().map(String::from)).collect())
}
