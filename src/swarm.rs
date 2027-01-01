use crate::container::{self, Container};
use crate::{image, network, ops, swarm_ca, util};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub type Filters = HashMap<String, Vec<String>>;

#[derive(Debug)]
pub struct SwarmError(pub u16, pub String);

impl std::fmt::Display for SwarmError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.1)
    }
}

impl std::error::Error for SwarmError {}

fn err(code: u16, msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(SwarmError(code, msg.into()))
}

pub const WORKER_ERR: &str = "This node is not a swarm manager. Worker nodes can't be used to view or modify cluster state. Please run this command on a manager node or promote the current node to a manager.";
const HEARTBEAT_TIMEOUT: i64 = 10 * NS;
const NOT_MANAGER: &str = "This node is not a swarm manager. Use \"docker swarm init\" or \"docker swarm join\" to connect this node to swarm and try again.";
const NS: i64 = 1_000_000_000;

pub fn dir() -> PathBuf {
    util::root().join("swarm")
}

fn state_path() -> PathBuf {
    dir().join("state.json")
}

pub fn active() -> bool {
    state_path().exists()
}

const LOCKED: &str = "Swarm is encrypted and needs to be unlocked before it can be used. Please use \"docker swarm unlock\" to unlock it.";
const VAULT_FIELDS: [&str; 6] = ["CAKey", "JoinTokens", "UnlockKey", "DataPathKey", "DataPathKeyNext", "DataPathKeyPrev"];
const SEALED: &[u8] = b"FDKENC1\0";

fn raw_state() -> Result<Value> {
    util::read_json(&state_path()).map_err(|_| err(503, NOT_MANAGER))
}

fn autolocked(s: &Value) -> bool {
    s["_autolock"].as_bool().unwrap_or(false) && !worker_state(s)
}

fn unlocked_path() -> PathBuf {
    let base = if crate::rootless::active() { crate::rootless::runtime_dir() } else { PathBuf::from("/run/fast-docker") };
    let tag = hex::encode(sha2::Digest::finalize(<sha2::Sha256 as sha2::Digest>::new_with_prefix(util::root().to_string_lossy().as_bytes())));
    base.join(format!("swarm-unlocked-{}.json", &tag[..16]))
}

fn unlocked_key() -> Option<String> {
    let u: Value = util::read_json(&unlocked_path()).ok()?;
    let pid = u["Pid"].as_i64().unwrap_or(-1);
    (pid == daemon_pid().map(i64::from).unwrap_or(0)).then(|| u["UnlockKey"].as_str().map(String::from)).flatten()
}

fn write_unlocked(key: &str) -> Result<()> {
    let p = unlocked_path();
    if let Some(d) = p.parent() {
        fs::create_dir_all(d)?;
    }
    util::write_json(&p, &json!({"Pid": daemon_pid().unwrap_or(0), "UnlockKey": key}))?;
    fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(())
}

fn read_vault(key: &str) -> Option<Value> {
    let data = fs::read(dir().join("vault.enc")).ok()?;
    serde_json::from_slice(&crate::swarm_rpc::open(key, &data)?).ok()
}

pub fn locked() -> bool {
    raw_state().map(|s| autolocked(&s) && unlocked_key().and_then(|k| read_vault(&k)).is_none()).unwrap_or(false)
}

fn require() -> Result<Value> {
    let mut s = raw_state()?;
    if autolocked(&s) {
        let vault = unlocked_key().and_then(|k| read_vault(&k)).ok_or_else(|| err(503, LOCKED))?;
        for (k, v) in vault.as_object().cloned().unwrap_or_default() {
            s[k] = v;
        }
    }
    Ok(s)
}

fn seal_file(path: &Path, key: Option<&str>) -> Result<()> {
    let Ok(data) = fs::read(path) else { return Ok(()) };
    let plain = match data.strip_prefix(SEALED) {
        Some(sealed) => unlocked_key().into_iter().chain(key.map(String::from)).find_map(|k| crate::swarm_rpc::open(&k, sealed)).ok_or_else(|| err(503, LOCKED))?,
        None => data,
    };
    let out = match key {
        Some(k) => [SEALED, &crate::swarm_rpc::seal(k, &plain)?].concat(),
        None => plain,
    };
    util::write_atomic(path, &out)?;
    fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(())
}

fn read_sealed(path: &Path) -> Result<Vec<u8>> {
    let data = fs::read(path)?;
    match data.strip_prefix(SEALED) {
        Some(sealed) => require().ok().and_then(|s| s["UnlockKey"].as_str().and_then(|k| crate::swarm_rpc::open(k, sealed))).ok_or_else(|| err(503, LOCKED)),
        None => Ok(data),
    }
}

fn write_data(path: &Path, data: &[u8], s: &Value) -> Result<()> {
    let out = match s["UnlockKey"].as_str().filter(|_| autolocked(s)) {
        Some(k) => [SEALED, &crate::swarm_rpc::seal(k, data)?].concat(),
        None => data.to_vec(),
    };
    util::write_atomic(path, &out)?;
    fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(())
}

fn sealed_files() -> Vec<PathBuf> {
    let mut out = vec![certs_dir().join("swarm-node.key")];
    for kind in ["secrets", "configs"] {
        if let Ok(rd) = fs::read_dir(kind_dir(kind)) {
            out.extend(rd.flatten().map(|e| e.path()).filter(|p| p.extension().map(|x| x == "data").unwrap_or(false)));
        }
    }
    out
}

fn save_state(s: &Value) -> Result<()> {
    let before = raw_state().ok().filter(autolocked).and_then(|_| unlocked_key());
    let after = s["UnlockKey"].as_str().filter(|_| autolocked(s)).map(String::from);
    let mut plain = s.clone();
    if let Some(key) = &after {
        let mut vault = json!({});
        if let Some(o) = plain.as_object_mut() {
            for k in VAULT_FIELDS {
                if let Some(v) = o.remove(k) {
                    vault[k] = v;
                }
            }
        }
        util::write_atomic(&dir().join("vault.enc"), &crate::swarm_rpc::seal(key, &serde_json::to_vec(&vault)?)?)?;
    }
    if before != after {
        for f in sealed_files() {
            seal_file(&f, after.as_deref())?;
        }
        match &after {
            Some(k) => write_unlocked(k)?,
            None => {
                let _ = fs::remove_file(dir().join("vault.enc"));
                let _ = fs::remove_file(unlocked_path());
            }
        }
    }
    util::write_json(&state_path(), &plain)
}

fn worker_state(s: &Value) -> bool {
    s["Role"] == "worker"
}

fn require_manager() -> Result<Value> {
    let s = require()?;
    if worker_state(&s) {
        return Err(err(503, WORKER_ERR));
    }
    for _ in 0..30 {
        if leader_id().is_some() {
            return Ok(s);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(err(503, NO_LEADER))
}

pub fn is_manager() -> bool {
    require().map(|s| !worker_state(&s)).unwrap_or(false)
}

pub fn is_worker() -> bool {
    require().map(|s| worker_state(&s)).unwrap_or(false)
}

fn lock() -> Result<util::FileLock> {
    util::lock_file(&dir().join("lock"))
}

fn lock_as_leader() -> Result<(util::FileLock, Value)> {
    let l = lock()?;
    let s = require()?;
    if worker_state(&s) {
        return Err(err(503, WORKER_ERR));
    }
    if !is_leader() {
        return Err(err(503, NO_LEADER));
    }
    Ok((l, s))
}

fn now() -> String {
    util::rfc3339(util::now_nanos())
}

pub fn new_id() -> String {
    const ALPHA: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut n = u128::from_str_radix(&util::random_id()[..32], 16).unwrap_or(0);
    let mut out = String::new();
    for _ in 0..25 {
        out.push(ALPHA[(n % 36) as usize] as char);
        n /= 36;
    }
    out
}

fn next_index(state: &mut Value) -> u64 {
    let i = state["_index"].as_u64().unwrap_or(10) + 1;
    state["_index"] = json!(i);
    i
}

fn kind_dir(kind: &str) -> PathBuf {
    dir().join(kind)
}

fn read_all(kind: &str) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    if let Ok(rd) = fs::read_dir(kind_dir(kind)) {
        for e in rd.flatten() {
            if e.path().extension().map(|x| x == "json").unwrap_or(false) {
                if let Ok(v) = util::read_json::<Value>(&e.path()) {
                    out.push(v);
                }
            }
        }
    }
    out.sort_by(|a, b| a["CreatedAt"].as_str().cmp(&b["CreatedAt"].as_str()).then(a["ID"].as_str().cmp(&b["ID"].as_str())));
    out
}

fn rev_path() -> PathBuf {
    dir().join("rev")
}

fn bump_rev() -> Result<()> {
    let _l = util::lock_file(&dir().join("rev.lock"))?;
    let (led, seq) = own_rev()?;
    util::write_atomic(&rev_path(), format!("{}:{}", led, seq + 1).as_bytes())
}

fn own_rev() -> Result<(u64, u64)> {
    match fs::read_to_string(rev_path()) {
        Ok(rev) => Ok(parse_rev(&rev)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((0, 0)),
        Err(e) => Err(anyhow!("read {}: {}", rev_path().display(), e)),
    }
}

fn current_rev() -> String {
    fs::read_to_string(rev_path()).unwrap_or_default()
}

fn write_obj_quiet(kind: &str, v: &Value) -> Result<()> {
    let id = v["ID"].as_str().ok_or_else(|| anyhow!("object without ID"))?;
    util::write_json(&kind_dir(kind).join(format!("{}.json", id)), v)
}

fn write_obj(kind: &str, v: &Value) -> Result<()> {
    write_obj_quiet(kind, v)?;
    bump_rev()
}

fn delete_obj(kind: &str, id: &str) -> Result<()> {
    let _ = fs::remove_file(kind_dir(kind).join(format!("{}.json", id)));
    bump_rev()
}

fn public(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().filter(|(k, _)| !k.starts_with('_')).map(|(k, v)| (k.clone(), v.clone())).collect()),
        other => other.clone(),
    }
}

fn touch(v: &mut Value, index: u64) {
    v["Version"] = json!({"Index": index});
    v["UpdatedAt"] = json!(now());
}

fn find_obj(kind: &str, key: &str, label: &str) -> Result<Value> {
    let all = read_all(kind);
    if let Some(v) = all.iter().find(|v| v["ID"] == key) {
        return Ok(v.clone());
    }
    if let Some(v) = all.iter().find(|v| v["Spec"]["Name"] == key) {
        return Ok(v.clone());
    }
    let hits: Vec<&Value> = all.iter().filter(|v| v["ID"].as_str().map(|i| i.starts_with(key)).unwrap_or(false)).collect();
    match hits.len() {
        1 => Ok(hits[0].clone()),
        0 => Err(err(404, format!("{} {} not found", label, key))),
        _ => Err(err(404, format!("{} {} is ambiguous ({} matches found)", label, key, hits.len()))),
    }
}

fn check_version(obj: &Value, version: Option<u64>) -> Result<()> {
    match version {
        Some(v) if obj["Version"]["Index"].as_u64() != Some(v) => Err(err(409, "rpc error: code = Unknown desc = update out of sequence")),
        None => Err(err(400, "invalid version: version parameter is required")),
        _ => Ok(()),
    }
}

fn labels_match(labels: &Value, wants: &[String]) -> bool {
    wants.iter().all(|w| match w.split_once('=') {
        Some((k, v)) => labels[k].as_str() == Some(v),
        None => labels.get(w).is_some(),
    })
}

fn filter_ok(f: &Filters, key: &str, pred: impl Fn(&str) -> bool) -> bool {
    match f.get(key) {
        Some(vs) if !vs.is_empty() => vs.iter().any(|v| pred(v)),
        _ => true,
    }
}

fn hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_string()
}

fn host_ip() -> String {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("8.8.8.8:53").and_then(|_| s.local_addr()))
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".into())
}

fn certs_dir() -> PathBuf {
    dir().join("certificates")
}

fn write_certs(ca: &str, cert: &str, key: Option<&[u8]>) -> Result<()> {
    fs::create_dir_all(certs_dir())?;
    util::write_atomic(&certs_dir().join("swarm-root-ca.crt"), ca.as_bytes())?;
    util::write_atomic(&certs_dir().join("swarm-node.crt"), cert.as_bytes())?;
    if let Some(k) = key {
        let p = certs_dir().join("swarm-node.key");
        let st = require().unwrap_or(Value::Null);
        write_data(&p, swarm_ca::pem("PRIVATE KEY", k).as_bytes(), &st)?;
    }
    Ok(())
}

fn local_ca() -> String {
    fs::read_to_string(certs_dir().join("swarm-root-ca.crt")).unwrap_or_default()
}

fn local_cert() -> String {
    fs::read_to_string(certs_dir().join("swarm-node.crt")).unwrap_or_default()
}

fn node_key_der() -> Option<Vec<u8>> {
    swarm_ca::pem_der(&String::from_utf8(read_sealed(&certs_dir().join("swarm-node.key")).ok()?).ok()?)
}

fn local_spki() -> Option<String> {
    use base64::Engine;
    swarm_ca::public_spki(&node_key_der()?).ok().map(|k| base64::engine::general_purpose::STANDARD.encode(k))
}

fn local_tls(server_name: &str) -> Result<crate::swarm_rpc::Tls> {
    let key = node_key_der().ok_or_else(|| err(503, LOCKED))?;
    Ok(crate::swarm_rpc::Tls { roots: swarm_ca::pem_ders(&local_ca()), chain: swarm_ca::pem_ders(&local_cert()), key: Some(key), server_name: server_name.to_string() })
}

fn ca_bundle(s: &Value) -> String {
    s["CABundle"].as_str().filter(|b| !b.is_empty()).or(s["CACert"].as_str()).unwrap_or_default().to_string()
}

fn bundle_digest(text: &str) -> String {
    hex::encode(<sha2::Sha256 as sha2::Digest>::digest(text.trim().as_bytes()))
}

fn issue_cert(s: &Value, spki_b64: &str, csr: &str, node_id: &str, role: &str) -> Result<String> {
    use base64::Engine;
    let leaf = match s["CAKey"].as_str().filter(|k| !k.is_empty()) {
        Some(key) => {
            let spki = base64::engine::general_purpose::STANDARD.decode(spki_b64)?;
            let expiry = s["Spec"]["CAConfig"]["NodeCertExpiry"].as_i64().filter(|e| *e > 0).unwrap_or(7_776_000_000_000_000) as i128;
            swarm_ca::issue(s["CACert"].as_str().unwrap_or_default(), key, &spki, node_id, role, s["ID"].as_str().unwrap_or_default(), expiry)?
        }
        None => external_sign(s, csr, node_id, role)?,
    };
    Ok(format!("{}{}", leaf, s["CrossCert"].as_str().unwrap_or_default()))
}

fn external_ca(spec: &Value) -> Option<Value> {
    spec["CAConfig"]["ExternalCAs"].as_array()?.iter().find(|e| e["Protocol"].as_str().unwrap_or("cfssl") == "cfssl" && e["URL"].as_str().map(|u| !u.is_empty()).unwrap_or(false)).cloned()
}

fn external_sign(s: &Value, csr: &str, node_id: &str, role: &str) -> Result<String> {
    let ou = format!("swarm-{}", role);
    external_request(s, csr, json!({"CN": node_id, "names": [{"O": s["ID"], "OU": ou}]}), json!([ou, node_id]), None)
}

fn external_request(s: &Value, csr: &str, subject: Value, hosts: Value, profile: Option<&str>) -> Result<String> {
    let ext = external_ca(&s["Spec"]).ok_or_else(|| err(500, "rpc error: code = Unavailable desc = no root CA signing key or external CA is available to issue node certificates"))?;
    let url = ext["URL"].as_str().unwrap_or_default();
    if csr.is_empty() {
        return Err(err(500, "rpc error: code = InvalidArgument desc = a certificate signing request is required by the external CA"));
    }
    let agent = if url.starts_with("https://") {
        let roots = swarm_ca::pem_ders(ext["CACert"].as_str().filter(|c| !c.is_empty()).unwrap_or(s["CACert"].as_str().unwrap_or_default()));
        ureq::AgentBuilder::new().tls_config(crate::swarm_rpc::https_config(roots)?).build()
    } else {
        ureq::agent()
    };
    let mut req = json!({"certificate_request": csr, "subject": subject, "hosts": hosts});
    if let Some(p) = profile.or(ext["Options"]["profile"].as_str()) {
        req["profile"] = json!(p);
    }
    let resp: Value = agent.post(url).timeout(Duration::from_secs(30)).send_json(req).map_err(|e| err(500, format!("rpc error: code = Unavailable desc = external CA {}: {}", url, e)))?.into_json()?;
    match resp["result"]["certificate"].as_str() {
        Some(c) if resp["success"].as_bool().unwrap_or(false) => Ok(format!("{}\n", c.trim())),
        _ => Err(err(500, format!("rpc error: code = Unavailable desc = external CA {} refused to sign: {}", url, resp["errors"]))),
    }
}

fn local_csr() -> String {
    node_key_der().and_then(|k| swarm_ca::csr(&k).ok()).unwrap_or_default()
}

fn token(s: &Value) -> String {
    swarm_ca::join_token(s["CACert"].as_str().unwrap_or_default(), &swarm_ca::token_secret())
}

fn token_secret_of(token: &str) -> String {
    swarm_ca::token_parts(token).map(|(_, s)| s).unwrap_or_default()
}

fn tls_info_json(ca: &str) -> Value {
    match swarm_ca::tls_info(ca) {
        Some(i) => json!({"TrustRoot": i.trust_root, "CertIssuerSubject": i.issuer_subject, "CertIssuerPublicKey": i.issuer_public_key}),
        None => json!({"TrustRoot": "", "CertIssuerSubject": "", "CertIssuerPublicKey": ""}),
    }
}

fn rotate_ca(s: &mut Value, ca: swarm_ca::Ca) -> Result<()> {
    let old_cert = s["CACert"].as_str().unwrap_or_default().to_string();
    s["CrossCert"] = json!(match s["CAKey"].as_str().filter(|k| !k.is_empty()) {
        Some(old_key) => swarm_ca::cross_sign(&ca.cert_pem, &old_cert, old_key)?,
        None => {
            let key = swarm_ca::pem_der(&ca.key_pem).ok_or_else(|| err(400, "rpc error: code = FailedPrecondition desc = the current root CA key is unavailable and the new root CA key cannot be used to request a cross-signed certificate"))?;
            let csr = swarm_ca::csr_with_subject(&key, "swarm-ca").map_err(|e| err(400, format!("rpc error: code = FailedPrecondition desc = cannot request a cross-signed root CA: {}", e)))?;
            external_request(s, &csr, json!({"CN": "swarm-ca"}), json!([]), Some("CA"))?
        }
    });
    s["CABundle"] = json!(format!("{}{}", ca.cert_pem, old_cert));
    s["CACert"] = json!(ca.cert_pem);
    s["CAKey"] = json!(ca.key_pem);
    for k in ["Worker", "Manager"] {
        let secret = token_secret_of(s["JoinTokens"][k].as_str().unwrap_or_default());
        s["JoinTokens"][k] = json!(swarm_ca::join_token(&ca.cert_pem, &secret));
    }
    let me = s["NodeID"].as_str().unwrap_or_default().to_string();
    if let Some(spki) = local_spki() {
        let cert = issue_cert(s, &spki, &local_csr(), &me, "manager")?;
        write_certs(&ca_bundle(s), &cert, None)?;
    }
    if let Ok(mut n) = util::read_json::<Value>(&kind_dir("nodes").join(format!("{}.json", me))) {
        n["Description"] = self_description();
        write_obj("nodes", &n)?;
    }
    Ok(())
}

fn default_spec() -> Value {
    json!({
        "Name": "default",
        "Labels": {},
        "Orchestration": {"TaskHistoryRetentionLimit": 5},
        "Raft": {"SnapshotInterval": 10000, "KeepOldSnapshots": 0, "LogEntriesForSlowFollowers": 500, "ElectionTick": 10, "HeartbeatTick": 1},
        "Dispatcher": {"HeartbeatPeriod": 5_000_000_000i64},
        "CAConfig": {"NodeCertExpiry": 7_776_000_000_000_000i64},
        "TaskDefaults": {},
        "EncryptionConfig": {"AutoLockManagers": false},
    })
}

fn cluster_json(s: &Value) -> Value {
    json!({
        "ID": s["ID"],
        "Version": s["Version"],
        "CreatedAt": s["CreatedAt"],
        "UpdatedAt": s["UpdatedAt"],
        "Spec": s["Spec"],
        "TLSInfo": tls_info_json(s["CACert"].as_str().unwrap_or_default()),
        "RootRotationInProgress": s["CrossCert"].as_str().map(|c| !c.is_empty()).unwrap_or(false),
        "DefaultAddrPool": s["DefaultAddrPool"],
        "SubnetSize": s["SubnetSize"],
        "DataPathPort": s["DataPathPort"],
    })
}

pub fn info_json() -> Value {
    if locked() {
        return json!({"NodeID": "", "NodeAddr": "", "LocalNodeState": "locked", "ControlAvailable": false, "Error": "", "RemoteManagers": null});
    }
    match require() {
        Ok(s) if worker_state(&s) => json!({
            "NodeID": s["NodeID"],
            "NodeAddr": s["AdvertiseAddr"],
            "LocalNodeState": "active",
            "ControlAvailable": false,
            "Error": "",
            "RemoteManagers": manager_nodes(&read_all("nodes")).iter().map(|n| json!({"NodeID": n["ID"], "Addr": manager_addr(n)})).collect::<Vec<_>>(),
        }),
        Ok(s) => {
            let nodes = read_all("nodes");
            let managers: Vec<Value> = manager_nodes(&nodes).iter().map(|n| json!({"NodeID": n["ID"], "Addr": manager_addr(n)})).collect();
            json!({
                "NodeID": s["NodeID"],
                "NodeAddr": s["AdvertiseAddr"],
                "LocalNodeState": "active",
                "ControlAvailable": true,
                "Error": "",
                "Nodes": nodes.len(),
                "Managers": managers.len(),
                "RemoteManagers": managers,
                "Cluster": cluster_json(&s),
            })
        }
        Err(_) => json!({"NodeID": "", "NodeAddr": "", "LocalNodeState": "inactive", "ControlAvailable": false, "Error": "", "RemoteManagers": null}),
    }
}

pub fn inspect() -> Result<Value> {
    let s = require_manager()?;
    let mut c = cluster_json(&s);
    c["JoinTokens"] = s["JoinTokens"].clone();
    Ok(c)
}

pub fn init(req: &Value) -> Result<String> {
    fs::create_dir_all(dir())?;
    let _l = lock()?;
    if active() && req["ForceNewCluster"].as_bool().unwrap_or(false) {
        let s = require()?;
        if worker_state(&s) {
            return Err(err(503, WORKER_ERR));
        }
        let me = s["NodeID"].as_str().unwrap_or_default().to_string();
        for mut n in read_all("nodes") {
            if n["ID"] != me.as_str() && n["Spec"]["Role"] == "manager" {
                n["Spec"]["Role"] = json!("worker");
                write_obj("nodes", &n)?;
            }
        }
        let new_term = candidacy(&me)?;
        drop(_l);
        become_leader(new_term)?;
        ensure_daemon()?;
        kick();
        return Ok(me);
    }
    if active() {
        return Err(err(503, "This node is already part of a swarm. Use \"docker swarm leave\" to leave this swarm and join another one."));
    }
    let addr = |k: &str| req[k].as_str().filter(|s| !s.is_empty()).map(|s| s.split(':').next().unwrap_or(s).to_string());
    let advertise = addr("AdvertiseAddr").filter(|a| a.parse::<Ipv4Addr>().is_ok()).or_else(|| addr("ListenAddr").filter(|a| a != "0.0.0.0" && a.parse::<Ipv4Addr>().is_ok())).unwrap_or_else(host_ip);
    let mut spec = default_spec();
    if let Some(m) = req["Spec"].as_object() {
        for (k, v) in m {
            if !v.is_null() && v != &json!({}) && v != &json!("") {
                spec[k] = v.clone();
            }
        }
    }
    let pools = req["DefaultAddrPool"].as_array().filter(|a| !a.is_empty()).cloned().unwrap_or_else(|| vec![json!("10.0.0.0/8")]);
    let t = now();
    let node_id = new_id();
    let cluster_id = new_id();
    let ca = swarm_ca::new_root()?;
    let node_key = swarm_ca::generate_key()?;
    let mut state = json!({
        "ID": cluster_id,
        "Spec": spec,
        "CACert": ca.cert_pem,
        "CAKey": ca.key_pem,
    });
    let node_cert = swarm_ca::issue(&ca.cert_pem, &ca.key_pem, &swarm_ca::public_spki(&node_key.pkcs8)?, &node_id, "manager", &cluster_id, spec["CAConfig"]["NodeCertExpiry"].as_i64().filter(|e| *e > 0).unwrap_or(7_776_000_000_000_000) as i128)?;
    write_certs(&ca.cert_pem, &node_cert, Some(&node_key.pkcs8))?;
    let node = json!({
        "ID": node_id,
        "Version": {"Index": 9},
        "CreatedAt": t,
        "UpdatedAt": t,
        "Spec": {"Labels": {}, "Role": "manager", "Availability": req["Availability"].as_str().filter(|a| !a.is_empty()).unwrap_or("active")},
        "Description": self_description(),
        "Status": {"State": "ready", "Addr": advertise},
    });
    let tokens = json!({"Worker": token(&state), "Manager": token(&state)});
    let extra = json!({
        "Role": "manager",
        "ListenAddr": req["ListenAddr"].as_str().filter(|s| !s.is_empty()).unwrap_or("0.0.0.0:2377"),
        "NodeID": node_id,
        "CreatedAt": t,
        "UpdatedAt": t,
        "Version": {"Index": 10},
        "JoinTokens": tokens,
        "AdvertiseAddr": advertise,
        "DefaultAddrPool": pools,
        "SubnetSize": req["SubnetSize"].as_u64().filter(|n| *n > 0).unwrap_or(24),
        "DataPathPort": req["DataPathPort"].as_u64().filter(|n| *n > 0).unwrap_or(4789),
        "_index": 10,
        "_ports": 30000,
        "_forceRotate": 0,
        "DataPathKey": util::random_id(),
        "_autolock": req["AutoLockManagers"].as_bool().unwrap_or(false),
    });
    for (k, v) in extra.as_object().cloned().unwrap_or_default() {
        state[k] = v;
    }
    if state["_autolock"] == true {
        state["UnlockKey"] = json!(new_unlock_key());
        state["Spec"]["EncryptionConfig"]["AutoLockManagers"] = json!(true);
    }
    for k in ["services", "tasks", "secrets", "configs", "run", "nodes"] {
        fs::create_dir_all(kind_dir(k))?;
    }
    save_state(&state)?;
    util::write_json(&raft_path(), &json!({"Term": 1, "VotedFor": node_id, "Leader": node_id, "LeaderSeen": t}))?;
    util::write_atomic(&rev_path(), b"1:0")?;
    write_obj("nodes", &node)?;
    drop(_l);
    if network::find("ingress").is_err() {
        network::create("ingress", network::CreateNet { driver: "overlay".into(), subnets: vec!["10.0.0.0/24".into()], ingress: true, ..Default::default() })?;
    }
    if network::find("docker_gwbridge").is_err() {
        let options = [(network::BRIDGE_NAME_OPTION, "docker_gwbridge"), (network::ICC_OPTION, "false"), (network::MASQUERADE_OPTION, "true")].into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        network::create("docker_gwbridge", network::CreateNet { subnets: vec!["172.18.0.0/16".into()], options, ..Default::default() })?;
    }
    ensure_daemon()?;
    Ok(node_id)
}

fn strip_port(a: &str) -> String {
    a.rsplit_once(':').map(|(h, _)| h.to_string()).unwrap_or_else(|| a.to_string())
}

pub fn join(req: &Value) -> Result<String> {
    fs::create_dir_all(dir())?;
    let _l = lock()?;
    if active() {
        return Err(err(503, "This node is already part of a swarm. Use \"docker swarm leave\" to leave this swarm and join another one."));
    }
    let remote = req["RemoteAddrs"].as_array().and_then(|a| a.first()).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).ok_or_else(|| err(400, "remote addresses are required to join a swarm"))?.to_string();
    let remote = if remote.contains(':') { remote } else { format!("{}:2377", remote) };
    let token = req["JoinToken"].as_str().unwrap_or_default();
    swarm_ca::token_parts(token).ok_or_else(|| err(400, "invalid join token"))?;
    let ca = crate::swarm_rpc::call(&remote, None, "ca", json!({}))?;
    let ca_pem = ca["CACert"].as_str().unwrap_or_default().to_string();
    let ca_bundle = ca["CABundle"].as_str().unwrap_or(&ca_pem).to_string();
    let tls = crate::swarm_rpc::Tls { roots: swarm_ca::pem_ders(&ca_bundle), chain: vec![], key: None, server_name: "swarm-manager".into() };
    let want = swarm_ca::token_digest_hex(token).unwrap_or_default();
    if hex::encode(swarm_ca::digest(&ca_pem)) != want {
        return Err(err(500, format!("error while validating Root CA Certificate: remote CA does not match fingerprint. Expected: {}", want)));
    }
    let node_key = swarm_ca::generate_key()?;
    let spki = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, swarm_ca::public_spki(&node_key.pkcs8)?);
    let mut remote = remote;
    let mut hops = 0;
    let (resp, advertise) = loop {
        let mut ch = crate::swarm_rpc::connect(&remote, Some(&tls))?;
        let advertise = req["AdvertiseAddr"].as_str().filter(|s| !s.is_empty()).map(strip_port).or_else(|| ch.local_ip()).unwrap_or_else(host_ip);
        let body = json!({"Description": self_description(), "AdvertiseAddr": advertise, "Availability": req["Availability"].as_str().filter(|a| !a.is_empty()).unwrap_or("active"), "PublicKey": spki, "Token": token, "CSR": swarm_ca::csr(&node_key.pkcs8)?});
        ch.send(&json!({"method": "join", "body": body}))?;
        let resp = ch.recv().map_err(|_| err(400, "rpc error: code = InvalidArgument desc = A valid join token is necessary to join this cluster"))?;
        if let Some(e) = resp["error"].as_str() {
            return Err(err(resp["code"].as_u64().unwrap_or(500) as u16, e));
        }
        match resp["result"]["Redirect"].as_str() {
            Some(r) if !r.is_empty() && hops < 3 => {
                remote = r.to_string();
                hops += 1;
            }
            Some(_) => return Err(err(503, NO_LEADER)),
            None => break (resp, advertise),
        }
    };
    let r = &resp["result"];
    let role = r["Role"].as_str().unwrap_or("worker").to_string();
    let c = &r["Cluster"];
    let state = json!({
        "Role": role,
        "ListenAddr": req["ListenAddr"].as_str().filter(|s| !s.is_empty()).unwrap_or("0.0.0.0:2377"),
        "ID": c["ID"],
        "NodeID": r["NodeID"],
        "CreatedAt": c["CreatedAt"],
        "UpdatedAt": c["UpdatedAt"],
        "Version": c["Version"],
        "Spec": c["Spec"],
        "DefaultAddrPool": c["DefaultAddrPool"],
        "SubnetSize": c["SubnetSize"],
        "DataPathPort": c["DataPathPort"],
        "AdvertiseAddr": advertise,
        "Manager": remote,
        "ManagerNodeID": r["ManagerNodeID"],
    });
    for k in ["services", "tasks", "secrets", "configs", "run", "nodes", "local"] {
        fs::create_dir_all(kind_dir(k))?;
    }
    write_certs(r["CACert"].as_str().unwrap_or(&ca_bundle), r["Cert"].as_str().unwrap_or_default(), Some(&node_key.pkcs8))?;
    save_state(&state)?;
    if role == "manager" {
        util::write_json(&raft_path(), &json!({"Term": r["Term"], "VotedFor": "", "Leader": r["ManagerNodeID"], "LeaderSeen": now()}))?;
    }
    drop(_l);
    if r["Replica"].is_object() {
        apply_snapshot(&r["Replica"], r["Rev"].as_str().unwrap_or_default())?;
    }
    ensure_daemon()?;
    Ok(role)
}

fn remove_overlays() {
    if let Ok(nets) = network::list() {
        for n in nets {
            if n.driver == "overlay" {
                let _ = network::remove_replica(&n.name);
            }
        }
    }
}

pub fn leave(force: bool) -> Result<()> {
    let s = match require() {
        Ok(s) => s,
        Err(_) if locked() => {
            if !force {
                return Err(err(503, "You are attempting to leave the swarm on a node that is participating as a manager. The only way to restore a swarm that has lost consensus is to reinitialize it with `--force-new-cluster`. Use `--force` to suppress this message."));
            }
            raw_state()?
        }
        Err(_) => return Err(err(503, "This node is not part of a swarm")),
    };
    let worker = worker_state(&s);
    if !worker && !force {
        let nodes = read_all("nodes");
        let mgrs = manager_nodes(&nodes);
        let reachable = mgrs.iter().filter(|n| node_ready(n)).count().max(1) as i64;
        let unreachable = mgrs.len() as i64 - reachable;
        let mut msg = "You are attempting to leave the swarm on a node that is participating as a manager. ".to_string();
        if reachable - 2 <= unreachable {
            if reachable == 1 && unreachable <= 0 {
                msg += "Removing the last manager erases all current state of the swarm. Use `--force` to ignore this message. ";
                return Err(err(503, msg));
            }
            msg += &format!("Removing this node leaves {} managers out of {}. Without a Raft quorum your swarm will be inaccessible. ", reachable - 1, reachable + unreachable);
        }
        msg += "The only way to restore a swarm that has lost consensus is to reinitialize it with `--force-new-cluster`. Use `--force` to suppress this message.";
        return Err(err(503, msg));
    }
    if !is_leader() {
        let target = leader_id().and_then(|l| node_addr(&l)).or_else(|| s["Manager"].as_str().map(String::from)).unwrap_or_default();
        if let Ok(tls) = local_tls("swarm-manager") {
            let _ = crate::swarm_rpc::call(&target, Some(&tls), "leave", json!({"NodeID": s["NodeID"]}));
        }
    }
    let single = manager_nodes(&read_all("nodes")).len() <= 1 && !worker;
    stop_daemon();
    let me = s["NodeID"].as_str().unwrap_or_default();
    for t in read_all("tasks") {
        if !single && t["NodeID"] != me {
            continue;
        }
        if let Some(c) = task_container(&with_local_status(&t)) {
            let _ = ops::remove(&c, true, false);
        }
    }
    let _ = image::remove_tree(&dir());
    let _ = fs::remove_file(unlocked_path());
    remove_overlays();
    Ok(())
}

pub fn update(version: Option<u64>, spec: &Value, rotate_worker: bool, rotate_manager: bool, rotate_unlock: bool) -> Result<()> {
    if forward("update", json!([version, spec, rotate_worker, rotate_manager, rotate_unlock]))?.is_some() {
        return Ok(());
    }
    update_local(version, spec, rotate_worker, rotate_manager, rotate_unlock)?;
    commit()
}

fn update_local(version: Option<u64>, spec: &Value, rotate_worker: bool, rotate_manager: bool, rotate_unlock: bool) -> Result<()> {
    let (_l, mut s) = lock_as_leader()?;
    check_version(&s, version)?;
    if spec.is_object() {
        s["Spec"] = spec.clone();
    }
    let signing_cert = spec["CAConfig"]["SigningCACert"].as_str().map(str::trim).filter(|c| !c.is_empty()).map(|c| format!("{}\n", c));
    let signing_key = spec["CAConfig"]["SigningCAKey"].as_str().filter(|k| !k.trim().is_empty()).map(String::from);
    if let Some(o) = s["Spec"]["CAConfig"].as_object_mut() {
        o.remove("SigningCAKey");
    }
    let force = spec["CAConfig"]["ForceRotate"].as_u64().unwrap_or(0);
    match (signing_cert, signing_key) {
        (Some(cert), _) if Some(cert.as_str()) == s["CACert"].as_str() && force == s["_forceRotate"].as_u64().unwrap_or(0) => {}
        (Some(cert), _) if Some(cert.as_str()) == s["CACert"].as_str() => {
            s["_forceRotate"] = json!(force);
            if let Some(o) = s["Spec"]["CAConfig"].as_object_mut() {
                o.remove("SigningCACert");
            }
            rotate_ca(&mut s, swarm_ca::new_root()?)?;
        }
        (Some(cert), Some(key)) => {
            swarm_ca::check_ca_pair(&cert, &key).map_err(|e| err(400, format!("rpc error: code = InvalidArgument desc = {}", e)))?;
            s["_forceRotate"] = json!(force);
            rotate_ca(&mut s, swarm_ca::Ca { cert_pem: cert, key_pem: key })?;
        }
        (Some(cert), None) if external_ca(spec).is_some() => {
            s["_forceRotate"] = json!(force);
            rotate_ca(&mut s, swarm_ca::Ca { cert_pem: cert, key_pem: String::new() })?;
        }
        (Some(_), None) => return Err(err(400, "rpc error: code = InvalidArgument desc = if a signing CA certificate is provided, its signing CA key must be provided as well, or an external CA must be configured")),
        (None, Some(_)) => return Err(err(400, "rpc error: code = InvalidArgument desc = if a signing CA key is provided, the signing CA cert must also be provided")),
        (None, None) if spec.is_object() && force != s["_forceRotate"].as_u64().unwrap_or(0) => {
            s["_forceRotate"] = json!(force);
            rotate_ca(&mut s, swarm_ca::new_root()?)?;
        }
        _ => {}
    }
    let autolock = s["Spec"]["EncryptionConfig"]["AutoLockManagers"].as_bool().unwrap_or(false);
    if autolock && (!s["_autolock"].as_bool().unwrap_or(false) || rotate_unlock) {
        s["UnlockKey"] = json!(new_unlock_key());
    }
    s["_autolock"] = json!(autolock);
    if !autolock {
        if let Some(o) = s.as_object_mut() {
            o.remove("UnlockKey");
        }
    }
    if rotate_worker {
        s["JoinTokens"]["Worker"] = json!(token(&s));
    }
    if rotate_manager {
        s["JoinTokens"]["Manager"] = json!(token(&s));
    }
    let i = next_index(&mut s);
    touch(&mut s, i);
    save_state(&s)?;
    bump_rev()?;
    Ok(())
}

pub fn unlock_key() -> Result<Value> {
    let s = require_manager()?;
    Ok(json!({"UnlockKey": s["UnlockKey"].as_str().unwrap_or_default()}))
}

fn new_unlock_key() -> String {
    use base64::Engine;
    let mut b = [0u8; 32];
    let _ = std::io::Read::read_exact(&mut fs::File::open("/dev/urandom").expect("open /dev/urandom"), &mut b);
    format!("SWMKEY-1-{}", base64::engine::general_purpose::STANDARD_NO_PAD.encode(b))
}

pub fn unlock(key: &str) -> Result<()> {
    if !locked() {
        return Err(err(400, "swarm is not locked"));
    }
    if read_vault(key.trim()).is_none() {
        return Err(err(400, "invalid key"));
    }
    ensure_daemon()?;
    write_unlocked(key.trim())?;
    kick();
    Ok(())
}

fn self_description() -> Value {
    let mem = fs::read_to_string("/proc/meminfo").unwrap_or_default().lines().find_map(|l| l.strip_prefix("MemTotal:").and_then(|v| v.split_whitespace().next()).and_then(|v| v.parse::<i64>().ok())).unwrap_or(0) * 1024;
    let cpus = std::thread::available_parallelism().map(|n| n.get() as i64).unwrap_or(1);
    json!({
        "Hostname": hostname(),
        "Platform": {"Architecture": std::env::consts::ARCH, "OS": "linux"},
        "Resources": {"NanoCPUs": cpus * NS, "MemoryBytes": mem},
        "Engine": {"EngineVersion": crate::cli::VERSION, "Plugins": [{"Type": "Log", "Name": "json-file"}, {"Type": "Network", "Name": "bridge"}, {"Type": "Network", "Name": "overlay"}, {"Type": "Volume", "Name": "local"}]},
        "TLSInfo": tls_info_json(&swarm_ca::first_pem(&local_ca())),
    })
}

fn node_ready(n: &Value) -> bool {
    n["Status"]["State"] == "ready"
}

pub fn nodes(f: &Filters) -> Result<Vec<Value>> {
    require_manager()?;
    let leader = leader_id().unwrap_or_default();
    Ok(read_all("nodes")
        .iter()
        .filter(|n| {
            filter_ok(f, "id", |v| n["ID"].as_str().unwrap_or_default().starts_with(v))
                && filter_ok(f, "name", |v| n["Description"]["Hostname"] == v)
                && filter_ok(f, "role", |v| n["Spec"]["Role"] == v)
                && filter_ok(f, "membership", |v| v == "accepted")
                && filter_ok(f, "node.label", |v| labels_match(&n["Spec"]["Labels"], &[v.to_string()]))
                && filter_ok(f, "label", |v| labels_match(&n["Description"]["Engine"]["Labels"], &[v.to_string()]))
        })
        .map(|n| node_view(n, &leader))
        .collect())
}

fn find_node(id: &str, state: &Value) -> Result<Value> {
    let all = read_all("nodes");
    let key = if id == "self" { state["NodeID"].as_str().unwrap_or_default() } else { id };
    if let Some(n) = all.iter().find(|n| n["ID"] == key) {
        return Ok(n.clone());
    }
    let by_name: Vec<&Value> = all.iter().filter(|n| n["Description"]["Hostname"] == key).collect();
    if by_name.len() == 1 {
        return Ok(by_name[0].clone());
    }
    let hits: Vec<&Value> = all.iter().filter(|n| !key.is_empty() && n["ID"].as_str().unwrap_or_default().starts_with(key)).collect();
    match (hits.len(), by_name.len()) {
        (1, _) => Ok(hits[0].clone()),
        (0, 0) => Err(err(404, format!("node {} not found", id))),
        _ => Err(err(404, format!("node {} is ambiguous ({} matches found)", id, hits.len().max(by_name.len())))),
    }
}

pub fn node(id: &str) -> Result<Value> {
    let s = require_manager()?;
    Ok(node_view(&find_node(id, &s)?, &leader_id().unwrap_or_default()))
}

pub fn node_update(id: &str, version: Option<u64>, spec: &Value) -> Result<()> {
    if forward("node_update", json!([id, version, spec]))?.is_some() {
        return Ok(());
    }
    node_update_local(id, version, spec)?;
    commit()?;
    let s = require()?;
    let me = s["NodeID"].as_str().unwrap_or_default().to_string();
    let mine: Value = util::read_json(&kind_dir("nodes").join(format!("{}.json", me))).unwrap_or(Value::Null);
    if mine["Spec"]["Role"] == "worker" {
        let next = manager_nodes(&read_all("nodes")).first().map(|n| manager_addr(n)).unwrap_or_default();
        step_down(None);
        set_state(|s| {
            s["Role"] = json!("worker");
            s["Manager"] = json!(next);
        })?;
        let _ = fs::remove_file(raft_path());
    }
    Ok(())
}

fn node_update_local(id: &str, version: Option<u64>, spec: &Value) -> Result<()> {
    let (_l, mut s) = lock_as_leader()?;
    let mut n = find_node(id, &s)?;
    check_version(&n, version)?;
    let nodes = read_all("nodes");
    let mgrs = manager_nodes(&nodes);
    if n["Spec"]["Role"] == "manager" && spec["Role"] == "worker" {
        if mgrs.len() <= 1 {
            return Err(err(400, "rpc error: code = FailedPrecondition desc = attempting to demote the last manager of the swarm"));
        }
        let remaining = mgrs.len() - 1;
        let reachable = mgrs.iter().filter(|m| m["ID"] != n["ID"] && node_ready(m)).count();
        if reachable < remaining / 2 + 1 {
            return Err(err(400, "rpc error: code = FailedPrecondition desc = can't remove member from the raft: this would result in a loss of quorum"));
        }
    }
    n["Spec"] = spec.clone();
    let i = next_index(&mut s);
    touch(&mut n, i);
    write_obj("nodes", &n)?;
    save_state(&s)?;
    drop(_l);
    kick();
    Ok(())
}

pub fn node_remove(id: &str, force: bool) -> Result<()> {
    if forward("node_remove", json!([id, force]))?.is_some() {
        return Ok(());
    }
    node_remove_local(id, force)?;
    commit()
}

fn node_remove_local(id: &str, force: bool) -> Result<()> {
    let (_l, mut s) = lock_as_leader()?;
    let n = find_node(id, &s)?;
    let nid = n["ID"].as_str().unwrap_or_default().to_string();
    if n["Spec"]["Role"] == "manager" {
        return Err(err(400, "rpc error: code = FailedPrecondition desc = node is a cluster manager and is a member of the raft cluster. It must be demoted to worker before removal"));
    }
    if !force && node_ready(&n) {
        return Err(err(400, format!("rpc error: code = FailedPrecondition desc = node {} is not down and can't be removed", nid)));
    }
    for t in read_all("tasks") {
        if t["NodeID"] == nid.as_str() {
            delete_task(&t)?;
        }
    }
    release_node_ips(&n);
    delete_obj("nodes", &nid)?;
    next_index(&mut s);
    save_state(&s)?;
    drop(_l);
    kick();
    Ok(())
}

fn spec_mode(spec: &Value) -> &'static str {
    let m = &spec["Mode"];
    if m.get("Global").is_some() {
        "global"
    } else if m.get("ReplicatedJob").is_some() {
        "replicated-job"
    } else if m.get("GlobalJob").is_some() {
        "global-job"
    } else {
        "replicated"
    }
}

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 63 && n.chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false) && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

fn normalize_spec(spec: &mut Value) -> Result<()> {
    if !spec.is_object() {
        return Err(err(400, "invalid service spec"));
    }
    if spec["TaskTemplate"]["ContainerSpec"]["Image"].as_str().map(|s| s.is_empty()).unwrap_or(true) {
        return Err(err(400, "rpc error: code = InvalidArgument desc = ContainerSpec: image reference must be provided"));
    }
    if spec.get("Mode").map(|m| m.is_null() || m == &json!({})).unwrap_or(true) {
        spec["Mode"] = json!({"Replicated": {"Replicas": 1}});
    }
    if let Some(r) = spec["Mode"].get_mut("Replicated") {
        if r.get("Replicas").map(|v| v.is_null()).unwrap_or(true) {
            r["Replicas"] = json!(1);
        }
    }
    if let Some(j) = spec["Mode"].get_mut("ReplicatedJob") {
        let total = j["TotalCompletions"].as_u64().or(j["MaxConcurrent"].as_u64()).unwrap_or(1);
        j["TotalCompletions"] = json!(total);
        if j["MaxConcurrent"].as_u64().unwrap_or(0) == 0 {
            j["MaxConcurrent"] = json!(1);
        }
    }
    let nets: Vec<Value> = spec["TaskTemplate"]["Networks"].as_array().cloned().or_else(|| spec["Networks"].as_array().cloned()).unwrap_or_default();
    let mut resolved = Vec::new();
    for n in nets {
        let target = n["Target"].as_str().unwrap_or_default();
        let net = network::find(target).map_err(|_| err(404, format!("network {} not found", target)))?;
        if net.driver != "overlay" {
            return Err(err(400, format!("rpc error: code = InvalidArgument desc = network {} is not eligible for docker services", net.name)));
        }
        let mut v = n.clone();
        v["Target"] = json!(net.id);
        resolved.push(v);
    }
    if resolved.is_empty() {
        if let Some(t) = spec["TaskTemplate"].as_object_mut() {
            t.remove("Networks");
        }
    } else {
        spec["TaskTemplate"]["Networks"] = Value::Array(resolved);
    }
    if let Some(o) = spec.as_object_mut() {
        o.remove("Networks");
    }
    for (kind, key) in [("secrets", "SecretID"), ("configs", "ConfigID")] {
        let field = if kind == "secrets" { "Secrets" } else { "Configs" };
        for r in spec["TaskTemplate"]["ContainerSpec"][field].as_array().cloned().unwrap_or_default() {
            let id = r[key].as_str().unwrap_or_default();
            if !kind_dir(kind).join(format!("{}.json", id)).exists() {
                return Err(err(404, format!("rpc error: code = InvalidArgument desc = {} not found: {}", &kind[..kind.len() - 1], id)));
            }
        }
    }
    Ok(())
}

fn resolve_ports(state: &mut Value, spec: &Value, svc_id: &str, previous: &Value) -> Result<Value> {
    let mut used: HashSet<u64> = HashSet::new();
    for s in read_all("services") {
        if s["ID"] == svc_id {
            continue;
        }
        for p in s["Endpoint"]["Ports"].as_array().cloned().unwrap_or_default() {
            if p["PublishMode"].as_str().unwrap_or("ingress") == "ingress" {
                used.insert(p["PublishedPort"].as_u64().unwrap_or(0));
            }
        }
    }
    let mut out = Vec::new();
    for p in spec["EndpointSpec"]["Ports"].as_array().cloned().unwrap_or_default() {
        let mut p = p.clone();
        let proto = p["Protocol"].as_str().filter(|s| !s.is_empty()).unwrap_or("tcp").to_string();
        let mode = p["PublishMode"].as_str().filter(|s| !s.is_empty()).unwrap_or("ingress").to_string();
        p["Protocol"] = json!(proto);
        p["PublishMode"] = json!(mode);
        let target = p["TargetPort"].as_u64().unwrap_or(0);
        let mut published = p["PublishedPort"].as_u64().unwrap_or(0);
        if mode == "ingress" {
            if published == 0 {
                published = previous.as_array().and_then(|a| a.iter().find(|q| q["TargetPort"].as_u64() == Some(target) && q["Protocol"] == json!(proto)).and_then(|q| q["PublishedPort"].as_u64())).unwrap_or(0);
            }
            if published == 0 {
                let mut next = state["_ports"].as_u64().unwrap_or(30000);
                while used.contains(&next) {
                    next += 1;
                }
                if next > 32767 {
                    return Err(err(400, "rpc error: code = ResourceExhausted desc = no more ports available in the dynamic port range"));
                }
                published = next;
                state["_ports"] = json!(next + 1);
            } else if used.contains(&published) {
                return Err(err(400, format!("rpc error: code = InvalidArgument desc = port '{}' is already in use by service", published)));
            }
            used.insert(published);
            p["PublishedPort"] = json!(published);
        }
        out.push(p);
    }
    Ok(Value::Array(out))
}

fn endpoint(spec: &Value, ports: Value) -> Value {
    let mode = spec["EndpointSpec"]["Mode"].as_str().filter(|s| !s.is_empty()).unwrap_or("vip");
    let mut es = spec["EndpointSpec"].clone();
    if !es.is_object() {
        es = json!({});
    }
    es["Mode"] = json!(mode);
    let mut e = json!({"Spec": es});
    if ports.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
        e["Ports"] = ports;
    }
    e
}

pub fn service_create(spec: &Value) -> Result<Value> {
    if let Some(v) = forward("service_create", json!([spec]))? {
        return Ok(v);
    }
    let r = service_create_local(spec)?;
    commit()?;
    Ok(r)
}

fn service_create_local(spec: &Value) -> Result<Value> {
    let mut spec = spec.clone();
    normalize_spec(&mut spec)?;
    let (_l, mut state) = lock_as_leader()?;
    let name = match spec["Name"].as_str().filter(|s| !s.is_empty()) {
        Some(n) => n.to_string(),
        None => container::generate_name(),
    };
    if !valid_name(&name) {
        return Err(err(400, format!("rpc error: code = InvalidArgument desc = name must be valid as a DNS name component: {}", name)));
    }
    if read_all("services").iter().any(|s| s["Spec"]["Name"] == name.as_str()) {
        return Err(err(409, format!("rpc error: code = AlreadyExists desc = service {} already exists", name)));
    }
    spec["Name"] = json!(name);
    let id = new_id();
    let ports = resolve_ports(&mut state, &spec, &id, &Value::Null)?;
    let i = next_index(&mut state);
    let t = now();
    let mut svc = json!({"ID": id, "Version": {"Index": i}, "CreatedAt": t, "UpdatedAt": t, "Spec": spec, "Endpoint": endpoint(&spec, ports)});
    assign_vips(&mut svc, &Value::Null)?;
    if spec_mode(&spec).ends_with("job") {
        svc["JobStatus"] = json!({"JobIteration": {"Index": i}, "LastExecution": t});
    }
    write_obj("services", &svc)?;
    save_state(&state)?;
    drop(_l);
    kick();
    Ok(json!({"ID": id, "Warnings": null}))
}

pub fn service_update(key: &str, version: Option<u64>, spec: &Value, rollback: bool) -> Result<Value> {
    if let Some(v) = forward("service_update", json!([key, version, spec, rollback]))? {
        return Ok(v);
    }
    let r = service_update_local(key, version, spec, rollback)?;
    commit()?;
    Ok(r)
}

fn service_update_local(key: &str, version: Option<u64>, spec: &Value, rollback: bool) -> Result<Value> {
    let (_l, mut state) = lock_as_leader()?;
    let mut svc = find_obj("services", key, "service")?;
    check_version(&svc, version)?;
    let old = svc["Spec"].clone();
    let new_spec = if rollback {
        let prev = svc["PreviousSpec"].clone();
        if prev.is_null() {
            return Err(err(400, format!("rpc error: code = FailedPrecondition desc = service {} does not have a previous spec", svc["ID"].as_str().unwrap_or_default())));
        }
        prev
    } else {
        let mut s = spec.clone();
        normalize_spec(&mut s)?;
        s
    };
    if new_spec["Name"] != old["Name"] {
        return Err(err(400, "rpc error: code = Unimplemented desc = renaming services is not supported"));
    }
    if spec_mode(&new_spec) != spec_mode(&old) {
        return Err(err(400, "rpc error: code = InvalidArgument desc = service mode change is not allowed"));
    }
    let svc_id = svc["ID"].as_str().unwrap_or_default().to_string();
    let ports = resolve_ports(&mut state, &new_spec, &svc_id, &svc["Endpoint"]["Ports"])?;
    let i = next_index(&mut state);
    let template_changed = new_spec["TaskTemplate"] != old["TaskTemplate"];
    svc["PreviousSpec"] = old;
    svc["Spec"] = new_spec.clone();
    let old_endpoint = svc["Endpoint"].clone();
    svc["Endpoint"] = endpoint(&new_spec, ports);
    assign_vips(&mut svc, &old_endpoint)?;
    touch(&mut svc, i);
    if template_changed {
        let t = now();
        svc["UpdateStatus"] = if rollback {
            json!({"State": "rollback_started", "StartedAt": t, "Message": "manually requested rollback"})
        } else {
            json!({"State": "updating", "StartedAt": t, "Message": "update in progress"})
        };
        if let Some(o) = svc.as_object_mut() {
            o.remove("_lastBatch");
        }
    }
    if spec_mode(&new_spec).ends_with("job") {
        svc["JobStatus"] = json!({"JobIteration": {"Index": i}, "LastExecution": now()});
    }
    write_obj("services", &svc)?;
    save_state(&state)?;
    drop(_l);
    kick();
    Ok(json!({"Warnings": null}))
}

pub fn service_remove(key: &str) -> Result<()> {
    if forward("service_remove", json!([key]))?.is_some() {
        return Ok(());
    }
    service_remove_local(key)?;
    commit()
}

fn service_remove_local(key: &str) -> Result<()> {
    let tasks = {
        let _l = lock_as_leader()?;
        let svc = find_obj("services", key, "service")?;
        let sid = svc["ID"].as_str().unwrap_or_default().to_string();
        release_vips(&sid, &svc["Endpoint"], &[]);
        delete_obj("services", &sid)?;
        read_all("tasks").into_iter().filter(|t| t["ServiceID"] == sid.as_str()).collect::<Vec<_>>()
    };
    std::thread::scope(|scope| {
        for t in &tasks {
            scope.spawn(move || {
                if let Some(c) = task_container(t) {
                    if c.running() {
                        let _ = ops::stop(&c, c.spec.stop_timeout, None);
                    }
                    if let Ok(c) = c.current() {
                        let _ = ops::remove(&c, true, false);
                    }
                }
            });
        }
    });
    {
        let _l = lock_as_leader()?;
        for t in &tasks {
            delete_task(t)?;
        }
    }
    kick();
    Ok(())
}

fn task_owner(tid: &str) -> String {
    format!("task-{}", tid)
}

fn node_owner(nid: &str) -> String {
    format!("node-{}", nid)
}

pub fn lease_owner_live(owner: &str) -> bool {
    if let Some(id) = owner.strip_prefix("vip-") {
        return service_exists(id);
    }
    if let Some(id) = owner.strip_prefix("task-") {
        return kind_dir("tasks").join(format!("{}.json", id)).exists();
    }
    if let Some(id) = owner.strip_prefix("node-") {
        return kind_dir("nodes").join(format!("{}.json", id)).exists();
    }
    false
}

fn release_task_ips(t: &Value) {
    let owner = task_owner(t["ID"].as_str().unwrap_or_default());
    for a in t["NetworksAttachments"].as_array().cloned().unwrap_or_default() {
        if let Ok(n) = network::find(a["Network"]["ID"].as_str().unwrap_or_default()) {
            network::release_ip(&n.name, &owner);
        }
    }
}

fn delete_task(t: &Value) -> Result<()> {
    let id = t["ID"].as_str().unwrap_or_default();
    release_task_ips(t);
    delete_obj("tasks", id)?;
    let _ = image::remove_tree(&kind_dir("run").join(id));
    Ok(())
}

fn release_node_ips(n: &Value) {
    let owner = node_owner(n["ID"].as_str().unwrap_or_default());
    for nid in n["_ips"].as_object().map(|m| m.keys().cloned().collect::<Vec<_>>()).unwrap_or_default() {
        if let Ok(net) = network::find(&nid) {
            network::release_ip(&net.name, &owner);
        }
    }
}

fn with_local_status(t: &Value) -> Value {
    let mut t = t.clone();
    if let Ok(l) = util::read_json::<Value>(&kind_dir("local").join(format!("{}.json", t["ID"].as_str().unwrap_or_default()))) {
        t["Status"] = l["Status"].clone();
    }
    t
}

fn first_addr(a: &Value) -> Option<Ipv4Addr> {
    a["Addresses"].as_array()?.first()?.as_str()?.split('/').next()?.parse().ok()
}

fn attachment_ip(t: &Value, net_id: &str) -> Option<Ipv4Addr> {
    t["NetworksAttachments"].as_array()?.iter().find(|a| a["Network"]["ID"] == net_id).and_then(first_addr)
}

fn has_ingress_ports(svc: &Value) -> bool {
    svc["Endpoint"]["Ports"].as_array().map(|a| a.iter().any(|p| p["PublishMode"] == "ingress")).unwrap_or(false)
}

fn network_json(n: &network::Network) -> Value {
    json!({
        "ID": n.id,
        "Version": {"Index": 1},
        "CreatedAt": util::rfc3339(n.created),
        "UpdatedAt": util::rfc3339(n.created),
        "Spec": {"Name": n.name, "Labels": n.labels, "DriverConfiguration": {"Name": "overlay"}, "Ingress": n.ingress, "Attachable": n.attachable, "Scope": "swarm"},
        "DriverState": {"Name": "overlay", "Options": n.options},
        "IPAMOptions": {"Driver": {"Name": "default"}, "Configs": [{"Subnet": n.subnet, "Gateway": n.gateway}]},
    })
}

fn allocate_attachments(svc: &Value, tid: &str) -> Result<Value> {
    let mut ids: Vec<String> = Vec::new();
    if has_ingress_ports(svc) {
        if let Ok(n) = network::find("ingress") {
            ids.push(n.id);
        }
    }
    for n in svc["Spec"]["TaskTemplate"]["Networks"].as_array().cloned().unwrap_or_default() {
        if let Some(t) = n["Target"].as_str() {
            if !ids.iter().any(|i| i == t) {
                ids.push(t.to_string());
            }
        }
    }
    let mut out = Vec::new();
    for id in ids {
        let n = network::find(&id)?;
        let (ip, _) = network::allocate(&n, &task_owner(tid), None, None)?;
        out.push(json!({"Network": network_json(&n), "Addresses": [format!("{}/{}", ip, n.prefix().1)]}));
    }
    Ok(Value::Array(out))
}

fn desired_count(svc: &Value, eligible: u64) -> u64 {
    let spec = &svc["Spec"];
    match spec_mode(spec) {
        "replicated" => spec["Mode"]["Replicated"]["Replicas"].as_u64().unwrap_or(1),
        "replicated-job" => spec["Mode"]["ReplicatedJob"]["MaxConcurrent"].as_u64().unwrap_or(1),
        _ => eligible,
    }
}

fn with_status(svc: &Value, tasks: &[Value], nodes: &[Value]) -> Value {
    let mut v = public(svc);
    let id = &svc["ID"];
    let mine: Vec<&Value> = tasks.iter().filter(|t| &t["ServiceID"] == id).collect();
    let running = mine.iter().filter(|t| t["DesiredState"] == "running" && t["Status"]["State"] == "running").count();
    let completed = mine.iter().filter(|t| t["Status"]["State"] == "complete").count();
    let eligible = nodes.iter().filter(|n| node_ok(n, &svc["Spec"])).count() as u64;
    let desired = match spec_mode(&svc["Spec"]) {
        "replicated-job" => svc["Spec"]["Mode"]["ReplicatedJob"]["MaxConcurrent"].as_u64().unwrap_or(1).min(svc["Spec"]["Mode"]["ReplicatedJob"]["TotalCompletions"].as_u64().unwrap_or(1).saturating_sub(completed as u64)),
        _ => desired_count(svc, eligible),
    };
    v["ServiceStatus"] = json!({"RunningTasks": running, "DesiredTasks": desired, "CompletedTasks": completed});
    v
}

pub fn services(f: &Filters, status: bool) -> Result<Vec<Value>> {
    require_manager()?;
    let tasks = read_all("tasks");
    let nodes = read_all("nodes");
    Ok(read_all("services")
        .iter()
        .filter(|s| {
            filter_ok(f, "id", |v| s["ID"].as_str().unwrap_or_default().starts_with(v))
                && filter_ok(f, "name", |v| s["Spec"]["Name"].as_str().unwrap_or_default().starts_with(v))
                && filter_ok(f, "mode", |v| spec_mode(&s["Spec"]) == v)
                && f.get("label").map(|l| labels_match(&s["Spec"]["Labels"], l)).unwrap_or(true)
        })
        .map(|s| if status { with_status(s, &tasks, &nodes) } else { public(s) })
        .collect())
}

pub fn service(key: &str) -> Result<Value> {
    require_manager()?;
    Ok(public(&find_obj("services", key, "service")?))
}

fn task_up_to_date(t: &Value, svc: &Value) -> bool {
    t["Spec"] == svc["Spec"]["TaskTemplate"]
}

pub fn tasks(f: &Filters) -> Result<Vec<Value>> {
    require_manager()?;
    let svcs = read_all("services");
    let by_id: HashMap<String, &Value> = svcs.iter().map(|s| (s["ID"].as_str().unwrap_or_default().to_string(), s)).collect();
    let state = require_manager()?;
    let node_ids: Option<Vec<String>> = f.get("node").filter(|v| !v.is_empty()).map(|vs| vs.iter().filter_map(|v| find_node(v, &state).ok()).filter_map(|n| n["ID"].as_str().map(String::from)).collect());
    Ok(read_all("tasks")
        .into_iter()
        .filter(|t| {
            let svc = by_id.get(t["ServiceID"].as_str().unwrap_or_default());
            let svc_name = svc.and_then(|s| s["Spec"]["Name"].as_str()).unwrap_or_default();
            filter_ok(f, "id", |v| t["ID"].as_str().unwrap_or_default().starts_with(v))
                && filter_ok(f, "service", |v| t["ServiceID"] == v || svc_name == v || (!v.is_empty() && t["ServiceID"].as_str().unwrap_or_default().starts_with(v)))
                && node_ids.as_ref().map(|ids| ids.iter().any(|i| t["NodeID"] == i.as_str())).unwrap_or(true)
                && filter_ok(f, "desired-state", |v| t["DesiredState"] == v || (v == "accepted" && t["DesiredState"] == "running"))
                && filter_ok(f, "name", |v| task_name(t, svc_name).starts_with(v))
                && f.get("label").map(|l| {
                    let mut labels = t["Spec"]["ContainerSpec"]["Labels"].clone();
                    if let (Some(m), Some(s)) = (labels.as_object_mut(), svc.and_then(|s| s["Spec"]["Labels"].as_object())) {
                        for (k, v) in s {
                            m.insert(k.clone(), v.clone());
                        }
                    }
                    labels_match(&labels, l)
                }).unwrap_or(true)
                && filter_ok(f, "_up-to-date", |v| v != "true" || svc.map(|s| task_up_to_date(t, s)).unwrap_or(false))
        })
        .map(|t| public(&t))
        .collect())
}

pub fn task(key: &str) -> Result<Value> {
    require_manager()?;
    Ok(public(&find_obj("tasks", key, "task")?))
}

fn task_name(t: &Value, svc_name: &str) -> String {
    match t["Slot"].as_u64() {
        Some(s) if s > 0 => format!("{}.{}", svc_name, s),
        _ if t.get("JobIteration").is_some() => format!("{}.0", svc_name),
        _ => format!("{}.{}", svc_name, t["NodeID"].as_str().unwrap_or_default()),
    }
}

fn container_name(t: &Value, svc_name: &str) -> String {
    format!("{}.{}", task_name(t, svc_name), t["ID"].as_str().unwrap_or_default())
}

fn task_container(t: &Value) -> Option<Container> {
    t["Status"]["ContainerStatus"]["ContainerID"].as_str().filter(|s| !s.is_empty()).and_then(|id| Container::load(id).ok())
}

pub fn secrets(kind: &str, f: &Filters) -> Result<Vec<Value>> {
    require_manager()?;
    Ok(read_all(kind)
        .iter()
        .filter(|s| {
            filter_ok(f, "id", |v| s["ID"].as_str().unwrap_or_default().starts_with(v))
                && filter_ok(f, "name", |v| s["Spec"]["Name"].as_str().unwrap_or_default().starts_with(v))
                && f.get("label").map(|l| labels_match(&s["Spec"]["Labels"], l)).unwrap_or(true)
        })
        .map(public)
        .collect())
}

pub fn secret(kind: &str, key: &str) -> Result<Value> {
    require_manager()?;
    Ok(public(&find_obj(kind, key, &kind[..kind.len() - 1])?))
}

pub fn secret_create(kind: &str, spec: &Value) -> Result<Value> {
    if let Some(v) = forward("secret_create", json!([kind, spec]))? {
        return Ok(v);
    }
    let r = secret_create_local(kind, spec)?;
    commit()?;
    Ok(r)
}

fn secret_create_local(kind: &str, spec: &Value) -> Result<Value> {
    use base64::Engine;
    let (_l, mut state) = lock_as_leader()?;
    let label = &kind[..kind.len() - 1];
    let name = spec["Name"].as_str().unwrap_or_default().to_string();
    if !valid_name(&name) {
        return Err(err(400, format!("rpc error: code = InvalidArgument desc = invalid name, only 64 [a-zA-Z0-9-_.] characters allowed, and the start and end character must be [a-zA-Z0-9]: {}", name)));
    }
    if read_all(kind).iter().any(|s| s["Spec"]["Name"] == name.as_str()) {
        return Err(err(409, format!("rpc error: code = AlreadyExists desc = {} {} already exists", label, name)));
    }
    let data = base64::engine::general_purpose::STANDARD.decode(spec["Data"].as_str().unwrap_or_default()).map_err(|_| err(400, format!("invalid {} data", label)))?;
    if kind == "secrets" && data.is_empty() && spec["Driver"].is_null() {
        return Err(err(400, "rpc error: code = InvalidArgument desc = secret data must be larger than 0 and less than 500000 bytes"));
    }
    let id = new_id();
    let i = next_index(&mut state);
    let t = now();
    let mut stored_spec = spec.clone();
    if kind == "secrets" {
        if let Some(o) = stored_spec.as_object_mut() {
            o.remove("Data");
        }
    }
    let mut obj = json!({"ID": id, "Version": {"Index": i}, "CreatedAt": t, "UpdatedAt": t, "Spec": stored_spec});
    if spec["Labels"].is_null() {
        obj["Spec"]["Labels"] = json!({});
    }
    let data_path = kind_dir(kind).join(format!("{}.data", id));
    write_data(&data_path, &data, &state)?;
    fs::set_permissions(&data_path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    write_obj(kind, &obj)?;
    save_state(&state)?;
    Ok(json!({"ID": id}))
}

pub fn secret_update(kind: &str, key: &str, version: Option<u64>, spec: &Value) -> Result<()> {
    if forward("secret_update", json!([kind, key, version, spec]))?.is_some() {
        return Ok(());
    }
    secret_update_local(kind, key, version, spec)?;
    commit()
}

fn secret_update_local(kind: &str, key: &str, version: Option<u64>, spec: &Value) -> Result<()> {
    let (_l, mut state) = lock_as_leader()?;
    let mut obj = find_obj(kind, key, &kind[..kind.len() - 1])?;
    check_version(&obj, version)?;
    if spec["Name"] != obj["Spec"]["Name"] {
        return Err(err(400, "rpc error: code = InvalidArgument desc = only updates to Labels are allowed"));
    }
    obj["Spec"]["Labels"] = spec["Labels"].clone();
    let i = next_index(&mut state);
    touch(&mut obj, i);
    write_obj(kind, &obj)?;
    save_state(&state)
}

pub fn secret_remove(kind: &str, key: &str) -> Result<()> {
    if forward("secret_remove", json!([kind, key]))?.is_some() {
        return Ok(());
    }
    secret_remove_local(kind, key)?;
    commit()
}

fn secret_remove_local(kind: &str, key: &str) -> Result<()> {
    let _l = lock_as_leader()?;
    let obj = find_obj(kind, key, &kind[..kind.len() - 1])?;
    let id = obj["ID"].as_str().unwrap_or_default();
    let (field, idkey) = if kind == "secrets" { ("Secrets", "SecretID") } else { ("Configs", "ConfigID") };
    let users: Vec<String> = read_all("services")
        .iter()
        .filter(|s| s["Spec"]["TaskTemplate"]["ContainerSpec"][field].as_array().map(|a| a.iter().any(|r| r[idkey] == id)).unwrap_or(false))
        .filter_map(|s| s["Spec"]["Name"].as_str().map(String::from))
        .collect();
    if !users.is_empty() {
        return Err(err(400, format!("rpc error: code = InvalidArgument desc = {} '{}' is in use by the following service: {}", &kind[..kind.len() - 1], obj["Spec"]["Name"].as_str().unwrap_or_default(), users.join(", "))));
    }
    delete_obj(kind, id)?;
    let _ = fs::remove_file(kind_dir(kind).join(format!("{}.data", id)));
    Ok(())
}

fn node_ok(n: &Value, spec: &Value) -> bool {
    if !node_ready(n) || n["Spec"]["Availability"] != "active" {
        return false;
    }
    spec["TaskTemplate"]["Placement"]["Constraints"].as_array().map(|cs| cs.iter().all(|c| constraint_ok(n, c.as_str().unwrap_or_default()))).unwrap_or(true)
}

fn pending_reason(nodes: &[Value], spec: &Value) -> String {
    let available = |n: &&Value| node_ready(n) && n["Spec"]["Availability"] == "active";
    let unavailable = nodes.iter().filter(|n| !available(n)).count();
    let constrained = nodes.iter().filter(|n| available(n) && !node_ok(n, spec)).count();
    let plural = |k: usize| if k == 1 { "node" } else { "nodes" };
    let mut parts = Vec::new();
    if constrained > 0 {
        parts.push(format!("scheduling constraints not satisfied on {} {}", constrained, plural(constrained)));
    }
    if unavailable > 0 {
        parts.push(format!("{} {} not available for new tasks", unavailable, plural(unavailable)));
    }
    format!("no suitable node ({})", parts.join("; "))
}

fn constraint_ok(n: &Value, c: &str) -> bool {
    let (k, v, eq) = match c.split_once("!=") {
        Some((k, v)) => (k.trim(), v.trim(), false),
        None => match c.split_once("==") {
            Some((k, v)) => (k.trim(), v.trim(), true),
            None => return false,
        },
    };
    let actual = match k {
        "node.id" => n["ID"].as_str().map(String::from),
        "node.hostname" => n["Description"]["Hostname"].as_str().map(String::from),
        "node.role" => n["Spec"]["Role"].as_str().map(String::from),
        "node.platform.os" => n["Description"]["Platform"]["OS"].as_str().map(String::from),
        "node.platform.arch" => n["Description"]["Platform"]["Architecture"].as_str().map(String::from),
        _ => k.strip_prefix("node.labels.").and_then(|l| n["Spec"]["Labels"][l].as_str().map(String::from)).or_else(|| k.strip_prefix("engine.labels.").and_then(|l| n["Description"]["Engine"]["Labels"][l].as_str().map(String::from))),
    };
    let m = actual.map(|a| a.eq_ignore_ascii_case(v)).unwrap_or(false);
    m == eq
}

fn state_rank(s: &str) -> u8 {
    match s {
        "new" => 1,
        "allocated" => 2,
        "pending" => 3,
        "assigned" => 4,
        "accepted" => 5,
        "preparing" => 6,
        "ready" => 7,
        "starting" => 8,
        "running" => 9,
        "complete" => 10,
        "shutdown" => 11,
        "failed" => 12,
        "rejected" => 13,
        "remove" => 14,
        "orphaned" => 15,
        _ => 0,
    }
}

fn terminal(s: &str) -> bool {
    state_rank(s) > state_rank("running")
}

fn set_status(t: &mut Value, state: &str, msg: &str, err_msg: &str) {
    let mut st = t["Status"].clone();
    if !st.is_object() {
        st = json!({});
    }
    st["Timestamp"] = json!(now());
    st["State"] = json!(state);
    st["Message"] = json!(msg);
    if err_msg.is_empty() {
        if let Some(o) = st.as_object_mut() {
            o.remove("Err");
        }
    } else {
        st["Err"] = json!(err_msg);
    }
    if st.get("PortStatus").is_none() {
        st["PortStatus"] = json!({});
    }
    t["Status"] = st;
}

fn new_task(svc: &Value, slot: u64, node_id: &str, index: u64, desired: &str) -> Result<Value> {
    let t = now();
    let id = new_id();
    let mut task = json!({
        "ID": id,
        "Version": {"Index": index},
        "CreatedAt": t,
        "UpdatedAt": t,
        "Labels": {},
        "Spec": svc["Spec"]["TaskTemplate"],
        "ServiceID": svc["ID"],
        "NodeID": node_id,
        "Status": {"Timestamp": t, "State": "new", "Message": "created", "PortStatus": {}},
        "DesiredState": desired,
    });
    if slot > 0 {
        task["Slot"] = json!(slot);
    }
    if let Some(j) = svc["JobStatus"]["JobIteration"].as_object() {
        task["JobIteration"] = Value::Object(j.clone());
    }
    if !node_id.is_empty() {
        let atts = allocate_attachments(svc, &id)?;
        if atts.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
            task["NetworksAttachments"] = atts;
        }
    }
    Ok(task)
}

fn template(s: &str, ctx: &BTreeMap<&str, String>) -> String {
    let mut out = s.to_string();
    for (k, v) in ctx {
        for form in [format!("{{{{.{}}}}}", k), format!("{{{{ .{} }}}}", k)] {
            out = out.replace(&form, v);
        }
    }
    out
}

fn dur_secs(v: &Value) -> Option<i64> {
    v.as_i64().map(|n| n / NS)
}

fn write_ref_file(dir: &Path, name: &str, data: &[u8], file: &Value) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let p = dir.join(name.replace('/', "_"));
    fs::write(&p, data)?;
    let mode = file["Mode"].as_u64().map(|m| (m & 0o7777) as u32).unwrap_or(0o444);
    fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(mode))?;
    let uid = file["UID"].as_str().and_then(|u| u.parse().ok()).unwrap_or(0);
    let gid = file["GID"].as_str().and_then(|g| g.parse().ok()).unwrap_or(0);
    let c = util::cpath(&p);
    unsafe { libc::chown(c.as_ptr(), uid, gid) };
    Ok(p)
}

fn start_task(svc: &Value, task: &Value, state: &Value) -> Result<Container> {
    let svc_name = svc["Spec"]["Name"].as_str().unwrap_or_default();
    let tid = task["ID"].as_str().unwrap_or_default();
    let node_id = state["NodeID"].as_str().unwrap_or_default();
    let tt = &task["Spec"];
    let cs = &tt["ContainerSpec"];
    let mut ctx = BTreeMap::new();
    ctx.insert("Service.Name", svc_name.to_string());
    ctx.insert("Service.ID", svc["ID"].as_str().unwrap_or_default().to_string());
    ctx.insert("Task.ID", tid.to_string());
    ctx.insert("Task.Name", container_name(task, svc_name));
    ctx.insert("Task.Slot", task["Slot"].as_u64().map(|s| s.to_string()).unwrap_or_else(|| node_id.to_string()));
    ctx.insert("Node.ID", node_id.to_string());
    ctx.insert("Node.Hostname", hostname());
    ctx.insert("Node.Platform.OS", "linux".into());
    ctx.insert("Node.Platform.Architecture", std::env::consts::ARCH.into());
    let strs = |v: &Value| -> Vec<String> { v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(|s| template(s, &ctx))).collect()).unwrap_or_default() };
    let mut spec = container::Spec { image: cs["Image"].as_str().unwrap_or_default().to_string(), ..Default::default() };
    spec.hostname = cs["Hostname"].as_str().map(|h| template(h, &ctx)).unwrap_or_default();
    spec.tty = cs["TTY"].as_bool().unwrap_or(false);
    spec.open_stdin = cs["OpenStdin"].as_bool().unwrap_or(false);
    spec.read_only = cs["ReadOnly"].as_bool().unwrap_or(false);
    spec.init = cs["Init"].as_bool().unwrap_or(false);
    spec.stop_signal = cs["StopSignal"].as_str().unwrap_or_default().to_string();
    spec.stop_timeout = dur_secs(&cs["StopGracePeriod"]).or(Some(10));
    spec.group_add = strs(&cs["Groups"]);
    spec.cap_add = strs(&cs["CapabilityAdd"]);
    spec.cap_drop = strs(&cs["CapabilityDrop"]);
    spec.restart_policy = "no".into();
    if let Some(m) = cs["Sysctls"].as_object() {
        spec.sysctls = m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect();
    }
    for u in cs["Ulimits"].as_array().cloned().unwrap_or_default() {
        spec.ulimits.push(format!("{}={}:{}", u["Name"].as_str().unwrap_or_default(), u["Soft"].as_i64().unwrap_or(0), u["Hard"].as_i64().unwrap_or(0)));
    }
    for h in strs(&cs["Hosts"]) {
        let mut parts = h.split_whitespace();
        if let Some(ip) = parts.next() {
            for name in parts {
                spec.extra_hosts.push(format!("{}:{}", name, ip));
            }
        }
    }
    spec.dns = strs(&cs["DNSConfig"]["Nameservers"]);
    spec.dns_search = strs(&cs["DNSConfig"]["Search"]);
    let mut labels: BTreeMap<String, String> = cs["Labels"].as_object().map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect()).unwrap_or_default();
    labels.insert("com.docker.swarm.node.id".into(), node_id.into());
    labels.insert("com.docker.swarm.service.id".into(), svc["ID"].as_str().unwrap_or_default().into());
    labels.insert("com.docker.swarm.service.name".into(), svc_name.into());
    labels.insert("com.docker.swarm.task".into(), String::new());
    labels.insert("com.docker.swarm.task.id".into(), tid.into());
    labels.insert("com.docker.swarm.task.name".into(), container_name(task, svc_name));
    spec.labels = labels;
    let limits = &tt["Resources"]["Limits"];
    spec.nano_cpus = limits["NanoCPUs"].as_i64().unwrap_or(0);
    spec.memory = limits["MemoryBytes"].as_i64().unwrap_or(0);
    spec.pids_limit = limits["Pids"].as_i64().unwrap_or(0);
    spec.memory_reservation = tt["Resources"]["Reservations"]["MemoryBytes"].as_i64().unwrap_or(0);
    if let Some(name) = tt["LogDriver"]["Name"].as_str() {
        spec.log_driver = name.to_string();
        if let Some(o) = tt["LogDriver"]["Options"].as_object() {
            spec.log_opts = o.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect();
        }
    }
    if let Some(h) = cs["Healthcheck"].as_object() {
        let test: Vec<String> = h.get("Test").and_then(|t| t.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        if !test.is_empty() {
            spec.healthcheck = Some(crate::health::HealthConfig {
                test,
                interval: h.get("Interval").and_then(|v| v.as_i64()).unwrap_or(0),
                timeout: h.get("Timeout").and_then(|v| v.as_i64()).unwrap_or(0),
                retries: h.get("Retries").and_then(|v| v.as_i64()).unwrap_or(0),
                start_period: h.get("StartPeriod").and_then(|v| v.as_i64()).unwrap_or(0),
                start_interval: h.get("StartInterval").and_then(|v| v.as_i64()).unwrap_or(0),
            });
        }
    }
    let mut nets: Vec<(String, Vec<String>, String)> = Vec::new();
    for a in task["NetworksAttachments"].as_array().cloned().unwrap_or_default() {
        let nid = a["Network"]["ID"].as_str().unwrap_or_default();
        let net = network::find(nid)?;
        let ip = first_addr(&a).map(|i| i.to_string()).unwrap_or_default();
        let mut aliases = Vec::new();
        if !net.ingress {
            aliases.push(format!("tasks.{}", svc_name));
            if !vip_mode(&svc["Spec"]) {
                aliases.push(svc_name.to_string());
                if let Some(n) = tt["Networks"].as_array().and_then(|l| l.iter().find(|n| n["Target"] == nid)) {
                    aliases.extend(strs(&n["Aliases"]));
                }
            }
        }
        nets.push((net.name, aliases, ip));
    }
    match nets.split_first() {
        Some(((first, aliases, ip), rest)) => {
            spec.network = first.clone();
            spec.network_aliases = aliases.clone();
            spec.ip = ip.clone();
            spec.extra_networks = rest.iter().map(|(n, a, ip)| container::NetAttach { name: n.clone(), aliases: a.clone(), ipv4: ip.clone(), ..Default::default() }).collect();
        }
        None => spec.network = network::DEFAULT_NETWORK.into(),
    }
    let mut mounts: Vec<String> = Vec::new();
    for m in cs["Mounts"].as_array().cloned().unwrap_or_default() {
        let mut parts = vec![format!("type={}", m["Type"].as_str().unwrap_or("volume"))];
        if let Some(s) = m["Source"].as_str().filter(|s| !s.is_empty()) {
            parts.push(format!("source={}", template(s, &ctx)));
        }
        parts.push(format!("target={}", template(m["Target"].as_str().unwrap_or_default(), &ctx)));
        if m["ReadOnly"].as_bool().unwrap_or(false) {
            parts.push("readonly".into());
        }
        if let Some(sz) = m["TmpfsOptions"]["SizeBytes"].as_i64() {
            parts.push(format!("tmpfs-size={}", sz));
        }
        if let Some(d) = m["VolumeOptions"]["DriverConfig"]["Name"].as_str().filter(|d| !d.is_empty()) {
            parts.push(format!("volume-driver={}", d));
        }
        mounts.push(parts.join(","));
    }
    let run = kind_dir("run").join(tid);
    for (field, kind, idkey) in [("Secrets", "secrets", "SecretID"), ("Configs", "configs", "ConfigID")] {
        for r in cs[field].as_array().cloned().unwrap_or_default() {
            let file = &r["File"];
            if file.is_null() {
                continue;
            }
            let id = r[idkey].as_str().unwrap_or_default();
            let data = read_sealed(&kind_dir(kind).join(format!("{}.data", id))).map_err(|_| anyhow!("{} {} not found", &kind[..kind.len() - 1], id))?;
            let name = file["Name"].as_str().unwrap_or_default();
            let target = if name.starts_with('/') { name.to_string() } else if kind == "secrets" { format!("/run/secrets/{}", name) } else { format!("/{}", name) };
            let p = write_ref_file(&run.join(kind), &target, &data, file)?;
            mounts.push(format!("type=bind,source={},target={},readonly", p.display(), target));
        }
    }
    let mut publish = Vec::new();
    for p in svc["Endpoint"]["Ports"].as_array().cloned().unwrap_or_default() {
        if p["PublishMode"] == "host" {
            let published = p["PublishedPort"].as_u64().unwrap_or(0);
            let host = if published == 0 { String::new() } else { published.to_string() };
            publish.push(format!("{}:{}/{}", host, p["TargetPort"].as_u64().unwrap_or(0), p["Protocol"].as_str().unwrap_or("tcp")));
        }
    }
    let opts = ops::CreateOpts {
        name: Some(container_name(task, svc_name)),
        spec,
        cmd: Some(strs(&cs["Args"])).filter(|a| !a.is_empty()),
        entrypoint: Some(strs(&cs["Command"])).filter(|a| !a.is_empty()),
        env: strs(&cs["Env"]),
        volumes: vec![],
        mounts,
        tmpfs: vec![],
        publish,
        expose: vec![],
        workdir: cs["Dir"].as_str().filter(|s| !s.is_empty()).map(String::from),
        user: cs["User"].as_str().filter(|s| !s.is_empty()).map(String::from),
        pull: "missing".into(),
        platform: None,
        ..Default::default()
    };
    let mut sink = std::io::sink();
    let c = ops::create(opts, &mut sink)?;
    if let Err(e) = ops::start_detached(&c) {
        let _ = ops::remove(&c, true, false);
        return Err(e);
    }
    c.current()
}

fn observe(t: &mut Value) -> bool {
    let before = t["Status"].clone();
    let state = t["Status"]["State"].as_str().unwrap_or_default().to_string();
    if terminal(&state) || !matches!(state.as_str(), "starting" | "running") {
        return false;
    }
    match task_container(t) {
        None => set_status(t, "failed", "started", "task: container removed"),
        Some(c) => {
            t["Status"]["ContainerStatus"] = json!({"ContainerID": c.id, "PID": if c.running() { c.state.pid } else { 0 }, "ExitCode": c.state.exit_code});
            if c.running() {
                match c.state.health.as_str() {
                    "starting" => set_status(t, "starting", "starting", ""),
                    "unhealthy" => {
                        let _ = ops::stop(&c, Some(0), None);
                        set_status(t, "failed", "started", "task: non-zero exit (137): dockerexec: unhealthy container");
                    }
                    _ => {
                        if state != "running" {
                            set_status(t, "running", "started", "");
                        }
                    }
                }
            } else if c.state.exit_code == 0 && t["DesiredState"] != "shutdown" {
                set_status(t, "complete", "finished", "");
            } else if t["DesiredState"] == "shutdown" {
                set_status(t, "shutdown", "shutdown", "");
            } else {
                set_status(t, "failed", "started", &format!("task: non-zero exit ({})", c.state.exit_code));
            }
        }
    }
    t["Status"] != before
}

enum Action {
    Start(String),
    Stop(String),
    Remove(String),
}

fn restart_allowed(svc: &Value, slot_tasks: &[&Value], last: &Value) -> (bool, i64) {
    let rp = &svc["Spec"]["TaskTemplate"]["RestartPolicy"];
    let job = spec_mode(&svc["Spec"]).ends_with("job");
    let cond = rp["Condition"].as_str().filter(|s| !s.is_empty()).unwrap_or(if job { "on-failure" } else { "any" });
    let st = last["Status"]["State"].as_str().unwrap_or_default();
    let ok = match cond {
        "none" => false,
        "on-failure" => st == "failed" || st == "rejected",
        _ => !(job && st == "complete"),
    };
    let max = rp["MaxAttempts"].as_u64().unwrap_or(0);
    let exited = |t: &Value| matches!(t["Status"]["State"].as_str(), Some("failed") | Some("complete") | Some("rejected"));
    let restarts = slot_tasks.iter().filter(|t| exited(t)).count().saturating_sub(1) as u64;
    let delay = if exited(last) { rp["Delay"].as_i64().unwrap_or(5 * NS) } else { 0 };
    (ok && (max == 0 || restarts < max), delay)
}

fn age_nanos(ts: &Value) -> i64 {
    ts.as_str().and_then(util::parse_rfc3339).map(|t| (util::now_nanos() - t) as i64).unwrap_or(i64::MAX)
}

fn refresh_nodes(state: &mut Value) -> Result<Vec<Value>> {
    rotate_datapath_keys(state)?;
    let me = state["NodeID"].as_str().unwrap_or_default().to_string();
    let overlays: Vec<network::Network> = network::list()?.into_iter().filter(|n| n.driver == "overlay").collect();
    let mut nodes = read_all("nodes");
    for n in nodes.iter_mut() {
        let nid = n["ID"].as_str().unwrap_or_default().to_string();
        let mut changed = false;
        if nid != me && node_ready(n) && age_nanos(&n["_lastSeen"]) > HEARTBEAT_TIMEOUT {
            n["Status"]["State"] = json!("down");
            n["Status"]["Message"] = json!("heartbeat failure");
            changed = true;
        }
        let mut ips = n["_ips"].as_object().cloned().unwrap_or_default();
        let before = ips.len();
        ips.retain(|k, _| overlays.iter().any(|o| &o.id == k));
        changed |= ips.len() != before;
        for net in &overlays {
            if !ips.contains_key(&net.id) {
                let (ip, _) = network::allocate(net, &node_owner(&nid), None, None)?;
                ips.insert(net.id.clone(), json!(ip.to_string()));
                changed = true;
            }
        }
        if changed {
            n["_ips"] = Value::Object(ips);
            let i = next_index(state);
            touch(n, i);
            write_obj("nodes", n)?;
        }
    }
    if state["CrossCert"].as_str().map(|c| !c.is_empty()).unwrap_or(false) {
        let root = state["CACert"].clone();
        if nodes.iter().filter(|n| node_ready(n)).all(|n| n["Description"]["TLSInfo"]["TrustRoot"] == root) {
            if let Some(o) = state.as_object_mut() {
                o.remove("CrossCert");
            }
            state["CABundle"] = root.clone();
            if let Some(spki) = local_spki() {
                let cert = issue_cert(state, &spki, &local_csr(), &me, "manager")?;
                write_certs(root.as_str().unwrap_or_default(), &cert, None)?;
            }
            bump_rev()?;
        }
    }
    Ok(nodes)
}

fn live_task(t: &Value) -> bool {
    matches!(t["DesiredState"].as_str(), Some("running") | Some("complete")) && !terminal(t["Status"]["State"].as_str().unwrap_or_default())
}

#[derive(Default)]
struct Load {
    service: HashMap<(String, String), u64>,
    node: HashMap<String, u64>,
}

impl Load {
    fn add(&mut self, node: &str, svc: &str) {
        *self.service.entry((node.to_string(), svc.to_string())).or_default() += 1;
        *self.node.entry(node.to_string()).or_default() += 1;
    }

    fn pick(&self, eligible: &[&Value], svc: &str) -> String {
        eligible
            .iter()
            .map(|n| n["ID"].as_str().unwrap_or_default().to_string())
            .min_by_key(|id| (self.service.get(&(id.clone(), svc.to_string())).copied().unwrap_or(0), self.node.get(id).copied().unwrap_or(0), id.clone()))
            .unwrap_or_default()
    }
}

fn schedule(state: &mut Value, svc: &Value, slot: u64, node: &str, desired: &str, me: &str, actions: &mut Vec<Action>) -> Result<Value> {
    let i = next_index(state);
    let mut nt = new_task(svc, slot, node, i, desired)?;
    let id = nt["ID"].as_str().unwrap_or_default().to_string();
    if node != me {
        set_status(&mut nt, "assigned", "scheduler assigned task to node", "");
    }
    write_obj("tasks", &nt)?;
    if node == me {
        actions.push(Action::Start(id));
    }
    Ok(nt)
}

fn plan(state: &mut Value, actions: &mut Vec<Action>) -> Result<()> {
    let node_id = state["NodeID"].as_str().unwrap_or_default().to_string();
    let nodes = refresh_nodes(state)?;
    let node_by_id: HashMap<String, &Value> = nodes.iter().map(|n| (n["ID"].as_str().unwrap_or_default().to_string(), n)).collect();
    let services = read_all("services");
    let mut tasks = read_all("tasks");
    let svc_ids: HashSet<String> = services.iter().filter_map(|s| s["ID"].as_str().map(String::from)).collect();
    for t in tasks.iter_mut() {
        let local = t["NodeID"] == node_id.as_str();
        let mut changed = local && observe(t);
        let sid = t["ServiceID"].as_str().unwrap_or_default().to_string();
        if !svc_ids.contains(&sid) {
            let id = t["ID"].as_str().unwrap_or_default().to_string();
            actions.push(Action::Remove(id));
            continue;
        }
        let st = t["Status"]["State"].as_str().unwrap_or_default().to_string();
        let nid = t["NodeID"].as_str().unwrap_or_default();
        if !local && !nid.is_empty() && live_task(t) && !node_by_id.get(nid).map(|n| node_ready(n)).unwrap_or(false) {
            t["DesiredState"] = json!("shutdown");
            changed = true;
        }
        if terminal(&st) && t["DesiredState"] == "running" {
            t["DesiredState"] = json!(if st == "complete" { "complete" } else { "shutdown" });
            changed = true;
        }
        if changed {
            let i = next_index(state);
            touch(t, i);
            write_obj("tasks", t)?;
        }
    }
    let tasks: Vec<Value> = tasks.into_iter().filter(|t| svc_ids.contains(t["ServiceID"].as_str().unwrap_or_default())).collect();
    let mut load = Load::default();
    for t in tasks.iter().filter(|t| live_task(t)) {
        load.add(t["NodeID"].as_str().unwrap_or_default(), t["ServiceID"].as_str().unwrap_or_default());
    }
    let retention = state["Spec"]["Orchestration"]["TaskHistoryRetentionLimit"].as_u64().unwrap_or(5) as usize;
    for mut svc in services {
        let sid = svc["ID"].as_str().unwrap_or_default().to_string();
        let mine: Vec<&Value> = tasks.iter().filter(|t| t["ServiceID"] == sid.as_str()).collect();
        let mode = spec_mode(&svc["Spec"]);
        let global = mode.starts_with("global");
        let eligible: Vec<&Value> = nodes.iter().filter(|n| node_ok(n, &svc["Spec"])).collect();
        let node_fits = |nid: &str| node_by_id.get(nid).map(|n| node_ok(n, &svc["Spec"])).unwrap_or(false);
        let mut svc_changed = false;
        let slots: Vec<(u64, String)> = match mode {
            "replicated" => (1..=svc["Spec"]["Mode"]["Replicated"]["Replicas"].as_u64().unwrap_or(1)).map(|s| (s, String::new())).collect(),
            "replicated-job" => (0..svc["Spec"]["Mode"]["ReplicatedJob"]["TotalCompletions"].as_u64().unwrap_or(1)).map(|s| (s, String::new())).collect(),
            _ if eligible.is_empty() => vec![(0, String::new())],
            _ => eligible.iter().map(|n| (0, n["ID"].as_str().unwrap_or_default().to_string())).collect(),
        };
        let iteration = svc["JobStatus"]["JobIteration"].clone();
        let job = mode.ends_with("job");
        let mut concurrent = mine.iter().filter(|t| t["DesiredState"] == "running" || (job && t["DesiredState"] == "complete" && !terminal(t["Status"]["State"].as_str().unwrap_or_default()))).count() as u64;
        let max_concurrent = if mode == "replicated-job" { svc["Spec"]["Mode"]["ReplicatedJob"]["MaxConcurrent"].as_u64().unwrap_or(1) } else { u64::MAX };
        let update_cfg = if svc["UpdateStatus"]["State"].as_str().map(|s| s.starts_with("rollback")).unwrap_or(false) { svc["Spec"]["RollbackConfig"].clone() } else { svc["Spec"]["UpdateConfig"].clone() };
        let parallelism = update_cfg["Parallelism"].as_u64().map(|p| if p == 0 { u64::MAX } else { p }).unwrap_or(1);
        let delay = update_cfg["Delay"].as_i64().unwrap_or(0);
        let monitor = update_cfg["Monitor"].as_i64().unwrap_or(5 * NS);
        let start_first = update_cfg["Order"].as_str() == Some("start-first");
        let updating = matches!(svc["UpdateStatus"]["State"].as_str(), Some("updating") | Some("rollback_started"));
        let mut in_flight = mine.iter().filter(|t| t["DesiredState"] == "running" && task_up_to_date(t, &svc) && state_rank(t["Status"]["State"].as_str().unwrap_or_default()) < state_rank("running")).count() as u64;
        let mut batch_started = false;
        let batch_ok = age_nanos(&svc["_lastBatch"]) >= delay;
        for (slot, gnode) in &slots {
            let slot_tasks: Vec<&Value> = mine.iter().copied().filter(|t| if global { t["NodeID"] == gnode.as_str() || (t["NodeID"] == "" && t["Status"]["State"] == "pending") } else { t["Slot"].as_u64().unwrap_or(0) == *slot }).collect();
            let slot_eligible = if global { !gnode.is_empty() } else { !eligible.is_empty() };
            if job && iteration.is_object() && slot_tasks.iter().any(|t| t["JobIteration"] == iteration && t["Status"]["State"] == "complete") {
                continue;
            }
            let current: Option<&Value> = slot_tasks.iter().copied().rfind(|t| t["DesiredState"] == "running" || (job && t["DesiredState"] == "complete" && !terminal(t["Status"]["State"].as_str().unwrap_or_default())));
            match current {
                Some(cur) => {
                    if !job && !task_up_to_date(cur, &svc) && in_flight < parallelism && batch_ok && svc["UpdateStatus"]["State"] != "paused" && svc["UpdateStatus"]["State"] != "rollback_paused" && slot_eligible {
                        let cur_node = cur["NodeID"].as_str().unwrap_or_default();
                        let target = if global { gnode.clone() } else if node_fits(cur_node) { cur_node.to_string() } else { load.pick(&eligible, &sid) };
                        if !start_first {
                            let mut old = cur.clone();
                            old["DesiredState"] = json!("shutdown");
                            let i = next_index(state);
                            touch(&mut old, i);
                            write_obj("tasks", &old)?;
                            actions.push(Action::Stop(old["ID"].as_str().unwrap_or_default().to_string()));
                        }
                        let mut nt = schedule(state, &svc, *slot, &target, "running", &node_id, actions)?;
                        if start_first {
                            nt["_replaces"] = cur["ID"].clone();
                            write_obj("tasks", &nt)?;
                        }
                        load.add(&target, &sid);
                        in_flight += 1;
                        batch_started = true;
                    }
                }
                None => {
                    if !slot_eligible {
                        if !slot_tasks.iter().any(|t| t["Status"]["State"] == "pending" && t["DesiredState"] == "running") {
                            let i = next_index(state);
                            let mut nt = new_task(&svc, *slot, "", i, "running")?;
                            set_status(&mut nt, "pending", "pending task scheduling", &pending_reason(&nodes, &svc["Spec"]));
                            write_obj("tasks", &nt)?;
                        }
                        continue;
                    }
                    if concurrent >= max_concurrent {
                        continue;
                    }
                    if let Some(last) = slot_tasks.last() {
                        let (ok, rdelay) = restart_allowed(&svc, &slot_tasks, last);
                        if !ok || age_nanos(&last["Status"]["Timestamp"]) < rdelay {
                            continue;
                        }
                    }
                    let target = if global { gnode.clone() } else { load.pick(&eligible, &sid) };
                    schedule(state, &svc, *slot, &target, if job { "complete" } else { "running" }, &node_id, actions)?;
                    load.add(&target, &sid);
                    concurrent += 1;
                }
            }
        }
        for t in &mine {
            if t["Status"]["State"] == "pending" && t["DesiredState"] == "running" && !eligible.is_empty() {
                let mut old = (*t).clone();
                old["DesiredState"] = json!("shutdown");
                set_status(&mut old, "shutdown", "shutdown", "");
                let i = next_index(state);
                touch(&mut old, i);
                write_obj("tasks", &old)?;
            }
            if t["DesiredState"] == "running" && !matches!(t["Status"]["State"].as_str(), Some("pending")) && !node_fits(t["NodeID"].as_str().unwrap_or_default()) {
                let mut old = (*t).clone();
                old["DesiredState"] = json!("shutdown");
                let i = next_index(state);
                touch(&mut old, i);
                write_obj("tasks", &old)?;
                actions.push(Action::Stop(old["ID"].as_str().unwrap_or_default().to_string()));
            }
            if let Some(rep) = t["_replaces"].as_str() {
                if t["Status"]["State"] == "running" {
                    if let Some(old) = mine.iter().find(|o| o["ID"] == rep && o["DesiredState"] == "running") {
                        let mut old = (*old).clone();
                        old["DesiredState"] = json!("shutdown");
                        let i = next_index(state);
                        touch(&mut old, i);
                        write_obj("tasks", &old)?;
                        actions.push(Action::Stop(old["ID"].as_str().unwrap_or_default().to_string()));
                    }
                }
            }
            let slot_ok = job || global || slots.iter().any(|(s, _)| *s == t["Slot"].as_u64().unwrap_or(0));
            if !slot_ok && t["DesiredState"] == "running" {
                let mut old = (*t).clone();
                old["DesiredState"] = json!("shutdown");
                let i = next_index(state);
                touch(&mut old, i);
                write_obj("tasks", &old)?;
                actions.push(Action::Stop(old["ID"].as_str().unwrap_or_default().to_string()));
            }
            if !slot_ok && terminal(t["Status"]["State"].as_str().unwrap_or_default()) {
                actions.push(Action::Remove(t["ID"].as_str().unwrap_or_default().to_string()));
            }
        }
        if updating {
            let failed = mine.iter().find(|t| task_up_to_date(t, &svc) && matches!(t["Status"]["State"].as_str(), Some("failed") | Some("rejected")) && age_nanos(&t["Status"]["Timestamp"]) < monitor + 2 * NS && age_nanos(&svc["UpdateStatus"]["StartedAt"]) > 0 && t["CreatedAt"].as_str() >= svc["UpdateStatus"]["StartedAt"].as_str());
            let rolling_back = svc["UpdateStatus"]["State"] == "rollback_started";
            if let Some(f) = failed {
                let action = update_cfg["FailureAction"].as_str().unwrap_or("pause");
                let fid = f["ID"].as_str().unwrap_or_default();
                if action == "rollback" && !rolling_back && !svc["PreviousSpec"].is_null() {
                    let prev = svc["PreviousSpec"].clone();
                    svc["PreviousSpec"] = svc["Spec"].clone();
                    svc["Spec"] = prev;
                    svc["UpdateStatus"] = json!({"State": "rollback_started", "StartedAt": now(), "Message": format!("update rolled back due to failure or early termination of task {}", fid)});
                    svc_changed = true;
                } else if action != "continue" {
                    let st = if rolling_back { "rollback_paused" } else { "paused" };
                    svc["UpdateStatus"]["State"] = json!(st);
                    svc["UpdateStatus"]["Message"] = json!(format!("{} paused due to failure or early termination of task {}", if rolling_back { "rollback" } else { "update" }, fid));
                    svc_changed = true;
                }
            }
            let all_done = slots.iter().all(|(slot, gnode)| {
                mine.iter().any(|t| (if global { t["NodeID"] == gnode.as_str() } else { t["Slot"].as_u64().unwrap_or(0) == *slot }) && t["DesiredState"] == "running" && task_up_to_date(t, &svc) && t["Status"]["State"] == "running" && age_nanos(&t["Status"]["Timestamp"]) >= monitor)
            }) && !mine.iter().any(|t| t["DesiredState"] == "running" && !task_up_to_date(t, &svc));
            if !svc_changed && all_done && !batch_started {
                let rb = svc["UpdateStatus"]["State"] == "rollback_started";
                svc["UpdateStatus"]["State"] = json!(if rb { "rollback_completed" } else { "completed" });
                svc["UpdateStatus"]["CompletedAt"] = json!(now());
                svc["UpdateStatus"]["Message"] = json!(if rb { "rollback completed" } else { "update completed" });
                svc_changed = true;
            }
        }
        if batch_started {
            svc["_lastBatch"] = json!(now());
            svc_changed = true;
        }
        if svc_changed {
            let i = next_index(state);
            touch(&mut svc, i);
            write_obj("services", &svc)?;
        }
        let mut by_slot: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
        for t in &mine {
            if terminal(t["Status"]["State"].as_str().unwrap_or_default()) && t["DesiredState"] != "running" {
                let key = t["Slot"].as_u64().map(|s| s.to_string()).unwrap_or_else(|| t["NodeID"].as_str().unwrap_or_default().to_string());
                by_slot.entry(key).or_default().push(t);
            }
        }
        for (_, list) in by_slot {
            if list.len() > retention {
                for t in &list[..list.len() - retention] {
                    actions.push(Action::Remove(t["ID"].as_str().unwrap_or_default().to_string()));
                }
            }
        }
    }
    Ok(())
}

pub fn reconcile() -> Result<()> {
    if !active() || locked() {
        return Ok(());
    }
    check_quorum();
    if !is_leader() {
        return worker_tick();
    }
    let mut actions = Vec::new();
    {
        let (_l, mut state) = lock_as_leader()?;
        plan(&mut state, &mut actions)?;
        save_state(&state)?;
    }
    sync_overlay();
    for a in actions {
        match a {
            Action::Stop(id) => {
                if let Ok(t) = util::read_json::<Value>(&kind_dir("tasks").join(format!("{}.json", id))) {
                    if let Some(c) = task_container(&t) {
                        if stopping().lock().unwrap().insert(c.id.clone()) {
                            std::thread::spawn(move || {
                                let _ = ops::stop(&c, c.spec.stop_timeout, None);
                                stopping().lock().unwrap().remove(&c.id);
                                kick_self();
                            });
                        }
                    }
                }
            }
            Action::Remove(id) => {
                if let Ok(t) = util::read_json::<Value>(&kind_dir("tasks").join(format!("{}.json", id))) {
                    if let Some(c) = task_container(&t) {
                        let _ = ops::remove(&c, true, false);
                    }
                    let _l = lock_as_leader()?;
                    delete_task(&t)?;
                }
            }
            Action::Start(id) => {
                let (svc, task, state) = {
                    let (_l, mut state) = lock_as_leader()?;
                    let Ok(mut t) = util::read_json::<Value>(&kind_dir("tasks").join(format!("{}.json", id))) else { continue };
                    let Ok(svc) = util::read_json::<Value>(&kind_dir("services").join(format!("{}.json", t["ServiceID"].as_str().unwrap_or_default()))) else { continue };
                    set_status(&mut t, "preparing", "preparing", "");
                    let i = next_index(&mut state);
                    touch(&mut t, i);
                    write_obj("tasks", &t)?;
                    save_state(&state)?;
                    (svc, t, state)
                };
                let res = start_task(&svc, &task, &state);
                let (_l, mut state) = lock_as_leader()?;
                let Ok(mut t) = util::read_json::<Value>(&kind_dir("tasks").join(format!("{}.json", id))) else { continue };
                match res {
                    Ok(c) => {
                        t["Status"]["ContainerStatus"] = json!({"ContainerID": c.id, "PID": c.state.pid, "ExitCode": 0});
                        set_status(&mut t, "starting", "starting", "");
                        observe(&mut t);
                    }
                    Err(e) => {
                        let msg = crate::runtime::error_message(&e);
                        set_status(&mut t, "rejected", "preparing", &msg);
                        t["DesiredState"] = json!("shutdown");
                    }
                }
                let i = next_index(&mut state);
                touch(&mut t, i);
                write_obj("tasks", &t)?;
                save_state(&state)?;
            }
        }
    }
    sync_ingress();
    sync_vips();
    Ok(())
}

fn pid_path() -> PathBuf {
    dir().join("swarmd.pid")
}

fn daemon_pid() -> Option<i32> {
    let pid: i32 = fs::read_to_string(pid_path()).ok()?.trim().parse().ok()?;
    let cmd = fs::read(format!("/proc/{}/cmdline", pid)).ok()?;
    String::from_utf8_lossy(&cmd).contains("__swarmd").then_some(pid)
}

pub fn ensure_daemon() -> Result<()> {
    if !active() || daemon_pid().is_some() {
        return Ok(());
    }
    let exe = fs::read_link("/proc/self/exe")?;
    let log = fs::OpenOptions::new().create(true).append(true).open(dir().join("swarmd.log"))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("__swarmd").stdin(std::process::Stdio::null()).stdout(log.try_clone()?).stderr(log);
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut cmd, || {
            libc::setsid();
            Ok(())
        });
    }
    let child = cmd.spawn()?;
    util::write_atomic(&pid_path(), child.id().to_string().as_bytes())?;
    if let Ok(mut u) = util::read_json::<Value>(&unlocked_path()) {
        if u["Pid"].as_i64() == Some(0) {
            u["Pid"] = json!(child.id());
            util::write_json(&unlocked_path(), &u)?;
        }
    }
    Ok(())
}

fn stop_daemon() {
    if let Some(pid) = daemon_pid() {
        unsafe { libc::kill(pid, libc::SIGTERM) };
        for _ in 0..50 {
            if daemon_pid().is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn stopping() -> &'static Mutex<HashSet<String>> {
    static S: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashSet::new()))
}

fn kick_self() {
    unsafe { libc::kill(libc::getpid(), libc::SIGUSR1) };
}

pub fn kick() {
    let _ = ensure_daemon();
    if let Some(pid) = daemon_pid() {
        unsafe { libc::kill(pid, libc::SIGUSR1) };
    }
}

extern "C" fn on_usr1(_: libc::c_int) {}

pub fn daemon_main() -> i32 {
    unsafe {
        libc::signal(libc::SIGUSR1, on_usr1 as *const () as usize);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }
    if manager_nodes(&read_all("nodes")).len() > 1 {
        step_down(None);
    }
    if let Ok(s) = raw_state() {
        let listen = if worker_state(&s) { "0.0.0.0:2377".to_string() } else { s["ListenAddr"].as_str().unwrap_or("0.0.0.0:2377").to_string() };
        match TcpListener::bind(&listen) {
            Ok(l) => {
                std::thread::spawn(move || crate::swarm_rpc::serve(l, Arc::new(server_tls), Arc::new(handle_rpc)));
            }
            Err(e) => eprintln!("swarm: listen on {}: {}", listen, e),
        }
        std::thread::spawn(agent_loop);
    }
    loop {
        if !active() {
            return 0;
        }
        if let Err(e) = reconcile() {
            eprintln!("swarm reconcile: {:#}", e);
        }
        unsafe {
            let mut st = 0;
            while libc::waitpid(-1, &mut st, libc::WNOHANG) > 0 {}
            let ts = libc::timespec { tv_sec: 1, tv_nsec: 0 };
            libc::nanosleep(&ts, std::ptr::null_mut());
        }
    }
}

struct Ingress {
    stop: Arc<AtomicBool>,
}

type IngressMap = HashMap<(String, u16), (String, u16, Ingress)>;

fn ingress_map() -> &'static Mutex<IngressMap> {
    static M: OnceLock<Mutex<IngressMap>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

fn backends(service_id: &str) -> Vec<Ipv4Addr> {
    let Ok(ingress) = network::find("ingress") else { return vec![] };
    read_all("tasks")
        .iter()
        .filter(|t| t["ServiceID"] == service_id && t["DesiredState"] == "running" && t["Status"]["State"] == "running")
        .filter_map(|t| attachment_ip(t, &ingress.id))
        .collect()
}

fn serve_ingress(proto: &str, port: u16, service_id: String, target: u16, stop: Arc<AtomicBool>) -> Result<()> {
    let netns = crate::rootless::netns_fd();
    let rr = Arc::new(AtomicUsize::new(0));
    if proto == "udp" {
        let sock = UdpSocket::bind(("0.0.0.0", port))?;
        sock.set_read_timeout(Some(Duration::from_millis(500)))?;
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 65536];
            let peers: Arc<Mutex<HashMap<String, Arc<UdpSocket>>>> = Default::default();
            let sock = Arc::new(sock);
            while !stop.load(Ordering::SeqCst) {
                let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
                let key = from.to_string();
                let up = peers.lock().unwrap().get(&key).cloned();
                let up = match up {
                    Some(u) => u,
                    None => {
                        let b = backends(&service_id);
                        if b.is_empty() {
                            continue;
                        }
                        let ip = b[rr.fetch_add(1, Ordering::SeqCst) % b.len()];
                        let u = match std::thread::spawn(move || {
                            if let Some(fd) = netns {
                                unsafe { libc::setns(fd, libc::CLONE_NEWNET) };
                            }
                            UdpSocket::bind("0.0.0.0:0").and_then(|u| u.connect((ip, target)).map(|_| u))
                        })
                        .join()
                        {
                            Ok(Ok(u)) => Arc::new(u),
                            _ => continue,
                        };
                        peers.lock().unwrap().insert(key.clone(), u.clone());
                        let (s2, u2) = (sock.clone(), u.clone());
                        std::thread::spawn(move || {
                            let _ = u2.set_read_timeout(Some(Duration::from_secs(180)));
                            let mut b = vec![0u8; 65536];
                            while let Ok(n) = u2.recv(&mut b) {
                                let _ = s2.send_to(&b[..n], from);
                            }
                        });
                        u
                    }
                };
                let _ = up.send(&buf[..n]);
            }
        });
        return Ok(());
    }
    let l = TcpListener::bind(("0.0.0.0", port))?;
    std::thread::spawn(move || {
        for conn in l.incoming() {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let Ok(conn) = conn else { continue };
            let b = backends(&service_id);
            if b.is_empty() {
                continue;
            }
            let ip = b[rr.fetch_add(1, Ordering::SeqCst) % b.len()];
            std::thread::spawn(move || {
                if let Some(fd) = netns {
                    unsafe { libc::setns(fd, libc::CLONE_NEWNET) };
                }
                if let Ok(up) = TcpStream::connect((ip, target)) {
                    let _ = conn.set_nodelay(true);
                    let _ = up.set_nodelay(true);
                    let (c2, u2) = match (conn.try_clone(), up.try_clone()) {
                        (Ok(a), Ok(b)) => (a, b),
                        _ => return,
                    };
                    let t = std::thread::spawn(move || network::copy_close(c2, u2));
                    network::copy_close(up, conn);
                    let _ = t.join();
                }
            });
        }
    });
    Ok(())
}

fn sync_ingress() {
    let mut want: HashMap<(String, u16), (String, u16)> = HashMap::new();
    for s in read_all("services") {
        for p in s["Endpoint"]["Ports"].as_array().cloned().unwrap_or_default() {
            if p["PublishMode"] == "ingress" {
                let key = (p["Protocol"].as_str().unwrap_or("tcp").to_string(), p["PublishedPort"].as_u64().unwrap_or(0) as u16);
                want.insert(key, (s["ID"].as_str().unwrap_or_default().to_string(), p["TargetPort"].as_u64().unwrap_or(0) as u16));
            }
        }
    }
    let mut m = ingress_map().lock().unwrap();
    let stale: Vec<(String, u16)> = m.iter().filter(|(k, (sid, tp, _))| want.get(*k) != Some(&(sid.clone(), *tp))).map(|(k, _)| k.clone()).collect();
    for k in stale {
        if let Some((_, _, ing)) = m.remove(&k) {
            ing.stop.store(true, Ordering::SeqCst);
            if k.0 == "tcp" {
                let _ = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, k.1).into(), Duration::from_millis(200));
            }
        }
    }
    for (k, (sid, tp)) in want {
        if m.contains_key(&k) || k.1 == 0 {
            continue;
        }
        let stop = Arc::new(AtomicBool::new(false));
        match serve_ingress(&k.0, k.1, sid.clone(), tp, stop.clone()) {
            Ok(()) => {
                m.insert(k, (sid, tp, Ingress { stop }));
            }
            Err(e) => eprintln!("swarm ingress {}/{}: {:#}", k.1, k.0, e),
        }
    }
}

pub struct LogOpts {
    pub follow: bool,
    pub tail: Option<usize>,
    pub since: Option<i128>,
    pub timestamps: bool,
    pub stdout: bool,
    pub stderr: bool,
    pub details: bool,
}

fn details_prefix(node: &str, svc: &str, task: &str) -> String {
    format!("com.docker.swarm.node.id={},com.docker.swarm.service.id={},com.docker.swarm.task.id={}", node, svc, task)
}

fn log_containers(svc_id: &str, only_task: Option<&str>, node: &str, seen: &mut HashSet<String>) -> Vec<(String, Container)> {
    read_all("tasks")
        .iter()
        .filter(|t| t["ServiceID"] == svc_id && t["NodeID"] == node && only_task.map(|o| t["ID"] == o).unwrap_or(true))
        .filter_map(|t| {
            let tid = t["ID"].as_str().unwrap_or_default().to_string();
            if seen.contains(&tid) {
                return None;
            }
            let c = task_container(&with_local_status(t))?;
            seen.insert(tid.clone());
            Some((tid, c))
        })
        .collect()
}

fn log_frame(opts: &LogOpts, node: &str, svc_id: &str, tid: &str, e: &crate::logs::Entry) -> Vec<u8> {
    let mut line = Vec::new();
    if opts.timestamps {
        line.extend_from_slice(util::rfc3339(e.time).as_bytes());
        line.push(b' ');
    }
    if opts.details {
        line.extend_from_slice(details_prefix(node, svc_id, tid).as_bytes());
        line.push(b' ');
    }
    line.extend_from_slice(&e.log);
    crate::shim::frame(if e.stream == "stderr" { 2 } else { 1 }, &line)
}

fn log_wanted(opts: &LogOpts, e: &crate::logs::Entry) -> bool {
    (e.stream == "stderr" && opts.stderr) || (e.stream != "stderr" && opts.stdout)
}

fn log_entries(svc_id: &str, only_task: Option<&str>, opts: &LogOpts, node: &str) -> Vec<(i128, Vec<u8>)> {
    let mut entries = Vec::new();
    for (tid, c) in log_containers(svc_id, only_task, node, &mut HashSet::new()) {
        let ro = crate::logs::ReadOpts { follow: false, tail: opts.tail, since: opts.since, until: None, timestamps: false, details: false };
        let _ = crate::logs::read(&c.log_path(), &ro, || false, |e, _| {
            if log_wanted(opts, e) {
                entries.push((e.time, log_frame(opts, node, svc_id, &tid, e)));
            }
            true
        });
    }
    entries
}

fn follow_logs(svc_id: &str, only_task: Option<&str>, opts: &LogOpts, node: &str, start: i128, emit: &(dyn Fn(&[u8]) -> bool + Sync)) {
    let alive = AtomicBool::new(true);
    std::thread::scope(|scope| {
        let mut followed: HashSet<String> = HashSet::new();
        let mut first = true;
        while alive.load(Ordering::SeqCst) && (only_task.is_none() || first) {
            for (tid, c) in log_containers(svc_id, only_task, node, &mut HashSet::new()) {
                if !followed.insert(tid.clone()) {
                    continue;
                }
                let since = if first { Some(start) } else { opts.since };
                let alive = &alive;
                let cid = c.id.clone();
                scope.spawn(move || {
                    let ro = crate::logs::ReadOpts { follow: true, tail: if first { Some(0) } else { None }, since, until: None, timestamps: false, details: false };
                    let _ = crate::logs::read(&c.log_path(), &ro, || alive.load(Ordering::SeqCst) && Container::load(&cid).map(|c| c.running()).unwrap_or(false), |e, _| {
                        if !log_wanted(opts, e) {
                            return true;
                        }
                        let ok = emit(&log_frame(opts, node, svc_id, &tid, e));
                        if !ok {
                            alive.store(false, Ordering::SeqCst);
                        }
                        ok
                    });
                });
            }
            first = false;
            if !active() || find_obj("services", svc_id, "service").is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
            if !emit(&[]) {
                alive.store(false, Ordering::SeqCst);
            }
        }
    });
}

fn log_request(svc_id: &str, only_task: Option<&str>, opts: &LogOpts, follow: bool, start: i128) -> Value {
    json!({
        "ServiceID": svc_id,
        "TaskID": only_task,
        "Follow": follow,
        "Tail": opts.tail,
        "Since": opts.since.map(|s| s.to_string()),
        "Timestamps": opts.timestamps,
        "Stdout": opts.stdout,
        "Stderr": opts.stderr,
        "Details": opts.details,
        "Start": start.to_string(),
    })
}

fn serve_logs(body: &Value, ch: &mut crate::swarm_rpc::Channel) -> Result<Option<Value>> {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;
    let s = require()?;
    let node = s["NodeID"].as_str().unwrap_or_default().to_string();
    let svc_id = body["ServiceID"].as_str().unwrap_or_default().to_string();
    let only_task = body["TaskID"].as_str().map(String::from);
    let opts = LogOpts {
        follow: body["Follow"].as_bool().unwrap_or(false),
        tail: body["Tail"].as_u64().map(|t| t as usize),
        since: body["Since"].as_str().and_then(|s| s.parse().ok()),
        timestamps: body["Timestamps"].as_bool().unwrap_or(false),
        stdout: body["Stdout"].as_bool().unwrap_or(true),
        stderr: body["Stderr"].as_bool().unwrap_or(true),
        details: body["Details"].as_bool().unwrap_or(false),
    };
    if !opts.follow {
        let entries: Vec<Value> = log_entries(&svc_id, only_task.as_deref(), &opts, &node).into_iter().map(|(t, b)| json!([t.to_string(), b64.encode(b)])).collect();
        return Ok(Some(json!({"Entries": entries})));
    }
    let start = body["Start"].as_str().and_then(|s| s.parse().ok()).unwrap_or_else(util::now_nanos);
    let ch = Mutex::new(ch);
    follow_logs(&svc_id, only_task.as_deref(), &opts, &node, start, &|b: &[u8]| ch.lock().unwrap().send(&json!({"b": b64.encode(b)})).is_ok());
    Ok(None)
}

pub fn logs(service_or_task: &str, is_task: bool, opts: &LogOpts, out: &mut (dyn Write + Send)) -> Result<()> {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;
    let state = require_manager()?;
    let node = state["NodeID"].as_str().unwrap_or_default().to_string();
    let (svc_id, only_task) = if is_task {
        let t = find_obj("tasks", service_or_task, "task")?;
        (t["ServiceID"].as_str().unwrap_or_default().to_string(), Some(t["ID"].as_str().unwrap_or_default().to_string()))
    } else {
        let s = find_obj("services", service_or_task, "service")?;
        if s["Spec"]["TaskTemplate"]["ContainerSpec"]["TTY"].as_bool().unwrap_or(false) {
            return Err(err(400, "service logs are not supported for TTY services"));
        }
        (s["ID"].as_str().unwrap_or_default().to_string(), None)
    };
    let only = only_task.as_deref();
    let nodes = read_all("nodes");
    let remotes: Vec<(String, String)> = {
        let ids: BTreeSet<String> = read_all("tasks")
            .iter()
            .filter(|t| t["ServiceID"] == svc_id.as_str() && only.map(|o| t["ID"] == o).unwrap_or(true) && t["NodeID"] != node.as_str() && t["NodeID"] != "")
            .filter_map(|t| t["NodeID"].as_str().map(String::from))
            .collect();
        nodes.iter().filter(|n| ids.contains(n["ID"].as_str().unwrap_or_default()) && node_ready(n)).filter_map(|n| Some((n["Status"]["Addr"].as_str()?.to_string(), format!("swarm-{}", n["Spec"]["Role"].as_str().unwrap_or("worker"))))).collect()
    };
    let start = util::now_nanos();
    let mut entries = log_entries(&svc_id, only, opts, &node);
    for (addr, name) in &remotes {
        let Ok(tls) = local_tls(name) else { continue };
        if let Ok(r) = crate::swarm_rpc::call(addr, Some(&tls), "logs", log_request(&svc_id, only, opts, false, start)) {
            for e in r["Entries"].as_array().cloned().unwrap_or_default() {
                if let (Some(t), Ok(b)) = (e[0].as_str().and_then(|t| t.parse().ok()), b64.decode(e[1].as_str().unwrap_or_default())) {
                    entries.push((t, b));
                }
            }
        }
    }
    entries.sort_by_key(|(t, _)| *t);
    for (_, b) in &entries {
        out.write_all(b)?;
    }
    out.flush()?;
    if !opts.follow {
        return Ok(());
    }
    let out = Mutex::new(out);
    let alive = AtomicBool::new(true);
    let emit = |b: &[u8]| -> bool {
        let mut o = out.lock().unwrap();
        let ok = if b.is_empty() { o.flush().is_ok() } else { o.write_all(b).is_ok() };
        if !ok {
            alive.store(false, Ordering::SeqCst);
        }
        ok
    };
    std::thread::scope(|scope| {
        for (addr, name) in &remotes {
            let (emit, alive, b64) = (&emit, &alive, &b64);
            let req = log_request(&svc_id, only, opts, true, start);
            scope.spawn(move || {
                let Ok(tls) = local_tls(name) else { return };
                let Ok(mut ch) = crate::swarm_rpc::connect(addr, Some(&tls)) else { return };
                if ch.send(&json!({"method": "logs", "body": req})).is_err() {
                    return;
                }
                ch.set_timeout(Some(Duration::from_secs(5)));
                while alive.load(Ordering::SeqCst) {
                    let Ok(v) = ch.recv() else { break };
                    let Ok(b) = b64.decode(v["b"].as_str().unwrap_or_default()) else { break };
                    if !b.is_empty() && !emit(&b) {
                        break;
                    }
                }
            });
        }
        follow_logs(&svc_id, only, opts, &node, start, &emit);
        alive.store(false, Ordering::SeqCst);
    });
    Ok(())
}

pub fn service_exists(id: &str) -> bool {
    kind_dir("services").join(format!("{}.json", id)).exists()
}

fn vip_mode(spec: &Value) -> bool {
    spec["EndpointSpec"]["Mode"].as_str().unwrap_or("vip") != "dnsrr"
}

fn vip_owner(svc_id: &str) -> String {
    format!("vip-{}", svc_id)
}

fn assign_vips(svc: &mut Value, old: &Value) -> Result<()> {
    let sid = svc["ID"].as_str().unwrap_or_default().to_string();
    let targets: Vec<String> = if vip_mode(&svc["Spec"]) {
        svc["Spec"]["TaskTemplate"]["Networks"].as_array().map(|a| a.iter().filter_map(|n| n["Target"].as_str().map(String::from)).collect()).unwrap_or_default()
    } else {
        vec![]
    };
    let previous: Vec<Value> = old["VirtualIPs"].as_array().cloned().unwrap_or_default();
    release_vips(&sid, old, &targets);
    let mut vips = Vec::new();
    for t in &targets {
        if let Some(v) = previous.iter().find(|v| v["NetworkID"] == t.as_str()) {
            vips.push(v.clone());
            continue;
        }
        let n = network::find(t)?;
        let (ip, _) = network::allocate(&n, &vip_owner(&sid), None, None)?;
        let len = n.subnet.split('/').nth(1).unwrap_or("24");
        vips.push(json!({"NetworkID": n.id, "Addr": format!("{}/{}", ip, len)}));
    }
    if vips.is_empty() {
        if let Some(e) = svc["Endpoint"].as_object_mut() {
            e.remove("VirtualIPs");
        }
    } else {
        svc["Endpoint"]["VirtualIPs"] = Value::Array(vips);
    }
    Ok(())
}

fn release_vips(svc_id: &str, endpoint: &Value, keep: &[String]) {
    for v in endpoint["VirtualIPs"].as_array().cloned().unwrap_or_default() {
        let nid = v["NetworkID"].as_str().unwrap_or_default();
        if keep.iter().any(|k| k == nid) {
            continue;
        }
        if let Ok(n) = network::find(nid) {
            network::release_ip(&n.name, &vip_owner(svc_id));
        }
    }
}

pub fn vip_lookup(name: &str, networks: &[String]) -> Option<Ipv4Addr> {
    if !active() {
        return None;
    }
    let name = name.to_ascii_lowercase();
    for s in read_all("services") {
        if !vip_mode(&s["Spec"]) {
            continue;
        }
        let svc_name = s["Spec"]["Name"].as_str().unwrap_or_default().to_ascii_lowercase();
        for v in s["Endpoint"]["VirtualIPs"].as_array().cloned().unwrap_or_default() {
            let nid = v["NetworkID"].as_str().unwrap_or_default();
            let Ok(n) = network::find(nid) else { continue };
            if !networks.contains(&n.name) {
                continue;
            }
            let aliases: Vec<String> = s["Spec"]["TaskTemplate"]["Networks"]
                .as_array()
                .and_then(|a| a.iter().find(|x| x["Target"] == nid))
                .and_then(|x| x["Aliases"].as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(|a| a.as_str().map(|a| a.to_ascii_lowercase()))
                .collect();
            if svc_name == name || aliases.contains(&name) {
                return v["Addr"].as_str().and_then(|a| a.split('/').next()).and_then(|a| a.parse().ok());
            }
        }
    }
    None
}

#[derive(Debug, Default)]
struct VipPlan {
    vips: BTreeMap<String, (String, Ipv4Addr, Vec<Ipv4Addr>)>,
    snat: BTreeMap<String, (Ipv4Addr, Ipv4Addr)>,
}

fn vip_plan() -> VipPlan {
    let tasks = read_all("tasks");
    let mut out = BTreeMap::new();
    let mut snat = BTreeMap::new();
    for (nid, ip) in my_overlay_ips() {
        if let Ok(n) = network::find(&nid) {
            snat.insert(n.bridge.clone(), (n.gateway_ip(), ip));
        }
    }
    for s in read_all("services") {
        for v in s["Endpoint"]["VirtualIPs"].as_array().cloned().unwrap_or_default() {
            let Ok(n) = network::find(v["NetworkID"].as_str().unwrap_or_default()) else { continue };
            let Some(vip) = v["Addr"].as_str().and_then(|a| a.split('/').next()).and_then(|a| a.parse::<Ipv4Addr>().ok()) else { continue };
            let backends: Vec<Ipv4Addr> = tasks
                .iter()
                .filter(|t| t["ServiceID"] == s["ID"] && t["DesiredState"] == "running" && t["Status"]["State"] == "running")
                .filter_map(|t| attachment_ip(t, &n.id))
                .collect();
            out.insert(vip.to_string(), (n.bridge.clone(), vip, backends));
        }
    }
    VipPlan { vips: out, snat }
}

fn vip_state() -> &'static Mutex<String> {
    static S: OnceLock<Mutex<String>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(String::new()))
}

fn sync_vips() {
    let plan = vip_plan();
    let fingerprint = format!("{:?}", plan);
    let mut last = vip_state().lock().unwrap();
    if *last == fingerprint {
        return;
    }
    *last = fingerprint;
    drop(last);
    let res = crate::rootless::in_bridge_netns(|| apply_vips(&plan));
    if let Err(e) = res {
        eprintln!("swarm virtual IPs: {:#}", e);
        vip_state().lock().unwrap().clear();
    }
}

const VIP_CHAIN: &str = "FAST-DOCKER-SWARM-VIP";
const VIP_POST: &str = "FAST-DOCKER-SWARM-VIP-POST";

fn apply_vips(full: &VipPlan) -> Result<()> {
    let plan = &full.vips;
    let mut nl = crate::netlink::Netlink::open()?;
    let record = dir().join("vips.json");
    let assigned: BTreeMap<String, String> = util::read_json(&record).unwrap_or_default();
    for (ip, bridge) in &assigned {
        if plan.get(ip).map(|(b, _, _)| b == bridge).unwrap_or(false) {
            continue;
        }
        if let (Some(idx), Ok(addr)) = (crate::netlink::if_index(bridge), ip.parse::<Ipv4Addr>()) {
            let _ = nl.del_addr(idx, addr, 32);
        }
    }
    let mut now = BTreeMap::new();
    for (key, (bridge, vip, _)) in plan {
        if let Some(idx) = crate::netlink::if_index(bridge) {
            if assigned.get(key) != Some(bridge) {
                let _ = nl.add_addr(idx, *vip, 32);
            }
            now.insert(key.clone(), bridge.clone());
        }
    }
    util::write_json(&record, &now)?;
    let ipt = |args: &[&str]| network::run_iptables(args);
    for chain in [VIP_CHAIN, VIP_POST] {
        if !ipt(&["-t", "nat", "-L", chain, "-n"])? {
            ipt(&["-t", "nat", "-N", chain])?;
        }
        ipt(&["-t", "nat", "-F", chain])?;
    }
    for (hook, chain) in [("PREROUTING", VIP_CHAIN), ("OUTPUT", VIP_CHAIN), ("POSTROUTING", VIP_POST)] {
        if !ipt(&["-t", "nat", "-C", hook, "-j", chain])? {
            ipt(&["-t", "nat", "-I", hook, "-j", chain])?;
        }
    }
    for (bridge, vip, backends) in plan.values() {
        let vip_s = format!("{}/32", vip);
        let n = backends.len();
        for (i, b) in backends.iter().enumerate() {
            let to = b.to_string();
            let every = (n - i).to_string();
            let mut args = vec!["-t", "nat", "-A", VIP_CHAIN, "-d", vip_s.as_str()];
            if i + 1 < n {
                args.extend(["-m", "statistic", "--mode", "nth", "--every", every.as_str(), "--packet", "0"]);
            }
            args.extend(["-j", "DNAT", "--to-destination", to.as_str()]);
            ipt(&args)?;
        }
        match full.snat.get(bridge) {
            Some((_, node_ip)) => ipt(&["-t", "nat", "-A", VIP_POST, "-o", bridge, "-m", "conntrack", "--ctorigdst", &vip_s, "-j", "SNAT", "--to-source", &node_ip.to_string()])?,
            None => ipt(&["-t", "nat", "-A", VIP_POST, "-o", bridge, "-m", "conntrack", "--ctorigdst", &vip_s, "-j", "MASQUERADE"])?,
        };
    }
    for (bridge, (gw, node_ip)) in &full.snat {
        ipt(&["-t", "nat", "-A", VIP_POST, "-o", bridge, "-s", &format!("{}/32", gw), "-j", "SNAT", "--to-source", &node_ip.to_string()])?;
    }
    Ok(())
}

pub fn network_in_use(net_id: &str) -> bool {
    read_all("services").iter().any(|s| s["Spec"]["TaskTemplate"]["Networks"].as_array().map(|a| a.iter().any(|n| n["Target"] == net_id)).unwrap_or(false))
}

fn cluster_subset(s: &Value) -> Value {
    json!({
        "ID": s["ID"],
        "CreatedAt": s["CreatedAt"],
        "UpdatedAt": s["UpdatedAt"],
        "Version": s["Version"],
        "Spec": s["Spec"],
        "DefaultAddrPool": s["DefaultAddrPool"],
        "SubnetSize": s["SubnetSize"],
        "DataPathPort": s["DataPathPort"],
    })
}

fn server_tls() -> Option<Arc<rustls::ServerConfig>> {
    crate::swarm_rpc::server_config(&local_tls("").ok()?).ok()
}

fn handle_rpc(peer: &crate::swarm_rpc::Peer, method: &str, body: Value, ch: &mut crate::swarm_rpc::Channel) -> Result<Option<Value>> {
    let denied = || err(403, "rpc error: code = PermissionDenied desc = Permission denied: unauthorized peer role");
    let is_self = || peer.node.is_some() && peer.node.as_deref() == body["NodeID"].as_str();
    let manager = peer.role.as_deref() == Some("manager");
    match method {
        "ca" => {
            let s = require()?;
            Ok(Some(json!({"CACert": s["CACert"], "CABundle": ca_bundle(&s)})))
        }
        "join" => {
            let s = require()?;
            let token = body["Token"].as_str().unwrap_or_default();
            let role = match token {
                t if !t.is_empty() && s["JoinTokens"]["Worker"] == t => "worker",
                t if !t.is_empty() && s["JoinTokens"]["Manager"] == t => "manager",
                _ => return Err(err(400, "rpc error: code = InvalidArgument desc = A valid join token is necessary to join this cluster")),
            };
            join_node(&body, ch.peer_ip(), role).map(Some)
        }
        "sync" if is_self() => sync_node(&body).map(Some),
        "leave" if is_self() => node_left(&body).map(Some),
        "vote" if manager => handle_vote(&body).map(Some),
        "api" if manager => handle_api(&body).map(Some),
        "logs" if manager => serve_logs(&body, ch),
        "sync" | "leave" | "vote" | "api" | "logs" => Err(denied()),
        _ => Err(err(400, format!("unknown swarm method {}", method))),
    }
}

fn redirect() -> Value {
    json!({"Redirect": leader_id().and_then(|l| node_addr(&l)).unwrap_or_default()})
}

fn join_node(body: &Value, peer: Option<String>, role: &str) -> Result<Value> {
    if !is_leader() {
        return Ok(redirect());
    }
    let (_l, mut s) = lock_as_leader()?;
    let nid = new_id();
    let t = now();
    let i = next_index(&mut s);
    let addr = body["AdvertiseAddr"].as_str().filter(|a| !a.is_empty()).map(String::from).or(peer).unwrap_or_default();
    let node = json!({
        "ID": nid,
        "Version": {"Index": i},
        "CreatedAt": t,
        "UpdatedAt": t,
        "Spec": {"Labels": {}, "Role": role, "Availability": body["Availability"].as_str().unwrap_or("active")},
        "Description": body["Description"],
        "Status": {"State": "ready", "Addr": addr},
        "_lastSeen": t,
    });
    write_obj("nodes", &node)?;
    save_state(&s)?;
    let cert = issue_cert(&s, body["PublicKey"].as_str().unwrap_or_default(), body["CSR"].as_str().unwrap_or_default(), &nid, role)?;
    let bundle = ca_bundle(&s);
    let mut resp = json!({"NodeID": nid, "Role": role, "Cluster": cluster_subset(&s), "ManagerNodeID": s["NodeID"], "Term": term(), "Rev": current_rev(), "Cert": cert, "CACert": bundle});
    if role == "manager" {
        resp["Replica"] = replica(&s)?;
    }
    drop(_l);
    kick_self();
    Ok(resp)
}

fn snapshot_for(s: &Value, nid: &str) -> Result<Value> {
    use base64::Engine;
    let tasks = read_all("tasks");
    let mut refs: HashSet<String> = HashSet::new();
    for t in tasks.iter().filter(|t| t["NodeID"] == nid) {
        for (field, key) in [("Secrets", "SecretID"), ("Configs", "ConfigID")] {
            for r in t["Spec"]["ContainerSpec"][field].as_array().cloned().unwrap_or_default() {
                if let Some(id) = r[key].as_str() {
                    refs.insert(id.to_string());
                }
            }
        }
    }
    let mut out = json!({
        "Cluster": cluster_subset(s),
        "Services": read_all("services"),
        "Tasks": tasks,
        "Nodes": read_all("nodes"),
        "Networks": serde_json::to_value(network::list()?.into_iter().filter(|n| n.driver == "overlay").collect::<Vec<_>>())?,
        "DataPathKey": s["DataPathKey"],
        "DataPathKeyNext": s["DataPathKeyNext"],
        "DataPathKeyPrev": s["DataPathKeyPrev"],
    });
    for kind in ["secrets", "configs"] {
        let mut items = Vec::new();
        for mut o in read_all(kind) {
            let id = o["ID"].as_str().unwrap_or_default().to_string();
            if !refs.contains(&id) {
                continue;
            }
            let data = read_sealed(&kind_dir(kind).join(format!("{}.data", id))).unwrap_or_default();
            o["_data"] = json!(base64::engine::general_purpose::STANDARD.encode(data));
            items.push(o);
        }
        out[kind] = Value::Array(items);
    }
    Ok(out)
}

fn sync_node(body: &Value) -> Result<Value> {
    let sender_manager = util::read_json::<Value>(&kind_dir("nodes").join(format!("{}.json", body["NodeID"].as_str().unwrap_or_default()))).map(|n| n["Spec"]["Role"] == "manager").unwrap_or(false);
    if let Some(t) = body["Term"].as_u64().filter(|t| sender_manager && *t > term()) {
        step_down(Some(t));
    }
    if !is_leader() {
        return Ok(redirect());
    }
    let (_l, mut s) = lock_as_leader()?;
    let nid = body["NodeID"].as_str().unwrap_or_default();
    let mut n: Value = util::read_json(&kind_dir("nodes").join(format!("{}.json", nid))).map_err(|_| err(404, format!("node {} not found", nid)))?;
    let mut changed = false;
    n["_lastSeen"] = json!(now());
    n["_rev"] = body["Rev"].clone();
    if !node_ready(&n) {
        n["Status"]["State"] = json!("ready");
        if let Some(st) = n["Status"].as_object_mut() {
            st.remove("Message");
        }
        changed = true;
    }
    if body["Description"].is_object() && body["Description"] != n["Description"] {
        n["Description"] = body["Description"].clone();
        changed = true;
    }
    if changed {
        let i = next_index(&mut s);
        touch(&mut n, i);
        write_obj("nodes", &n)?;
    } else {
        write_obj_quiet("nodes", &n)?;
    }
    for (tid, st) in body["Statuses"].as_object().cloned().unwrap_or_default() {
        let Ok(mut t) = util::read_json::<Value>(&kind_dir("tasks").join(format!("{}.json", tid))) else { continue };
        if t["NodeID"] != nid || t["Status"] == st {
            continue;
        }
        t["Status"] = st;
        let i = next_index(&mut s);
        touch(&mut t, i);
        write_obj("tasks", &t)?;
        changed = true;
    }
    if changed {
        save_state(&s)?;
    }
    let rev = current_rev();
    let role = n["Spec"]["Role"].as_str().unwrap_or("worker").to_string();
    let mut resp = json!({"Rev": rev, "Term": term(), "Leader": s["NodeID"], "Role": role});
    let bundle = ca_bundle(&s);
    if let Some(spki) = body["PublicKey"].as_str().filter(|k| !k.is_empty()) {
        if body["CertRole"].as_str() != Some(role.as_str()) || body["CADigest"].as_str() != Some(bundle_digest(&bundle).as_str()) {
            resp["Cert"] = json!(issue_cert(&s, spki, body["CSR"].as_str().unwrap_or_default(), nid, &role)?);
            resp["CACert"] = json!(bundle);
        }
    }
    if body["Rev"].as_str() != Some(rev.as_str()) {
        if role == "manager" {
            resp["Replica"] = replica(&s)?;
        } else {
            resp["Snapshot"] = snapshot_for(&s, nid)?;
        }
    }
    drop(_l);
    if changed {
        kick_self();
    }
    Ok(resp)
}

fn node_left(body: &Value) -> Result<Value> {
    if !is_leader() {
        return Ok(redirect());
    }
    let (_l, mut s) = lock_as_leader()?;
    let nid = body["NodeID"].as_str().unwrap_or_default();
    let mut n: Value = util::read_json(&kind_dir("nodes").join(format!("{}.json", nid))).map_err(|_| err(404, format!("node {} not found", nid)))?;
    n["Status"]["State"] = json!("down");
    n["Status"]["Message"] = json!("node left the swarm");
    let i = next_index(&mut s);
    touch(&mut n, i);
    write_obj("nodes", &n)?;
    save_state(&s)?;
    drop(_l);
    kick_self();
    Ok(json!({}))
}

fn replace_kind(kind: &str, items: &[Value]) -> Result<()> {
    fs::create_dir_all(kind_dir(kind))?;
    let keep: HashSet<String> = items.iter().filter_map(|v| v["ID"].as_str().map(|i| format!("{}.json", i))).collect();
    for v in items {
        write_obj_quiet(kind, v)?;
    }
    for e in fs::read_dir(kind_dir(kind))?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.ends_with(".json") && !keep.contains(&name) {
            let _ = fs::remove_file(e.path());
        }
    }
    Ok(())
}

fn apply_snapshot(snap: &Value, rev: &str) -> Result<()> {
    use base64::Engine;
    let nets: Vec<network::Network> = serde_json::from_value(snap["Networks"].clone()).unwrap_or_default();
    for n in &nets {
        network::adopt(n)?;
        if let Ok(l) = serde_json::from_value::<BTreeMap<String, String>>(snap["Leases"][&n.name].clone()) {
            network::set_leases(n, &l)?;
        }
    }
    {
        let _l = lock()?;
        let mut s = require()?;
        let me = s["NodeID"].as_str().unwrap_or_default().to_string();
        if let (Some(st), Some(o)) = (snap["State"].as_object(), s.as_object_mut()) {
            for k in VAULT_FIELDS {
                if !st.contains_key(k) {
                    o.remove(k);
                }
            }
        }
        if snap["DataPathKey"].is_string() {
            for k in ["DataPathKey", "DataPathKeyNext", "DataPathKeyPrev"] {
                s[k] = snap[k].clone();
            }
        }
        for part in ["Cluster", "State"] {
            if let Some(c) = snap[part].as_object() {
                for (k, v) in c {
                    s[k] = v.clone();
                }
            }
        }
        s["_rev"] = json!(rev);
        replace_kind("services", snap["Services"].as_array().map(|a| a.as_slice()).unwrap_or_default())?;
        let tasks: Vec<Value> = snap["Tasks"].as_array().cloned().unwrap_or_default().iter().map(|t| if t["NodeID"] == me.as_str() { with_local_status(t) } else { t.clone() }).collect();
        replace_kind("tasks", &tasks)?;
        replace_kind("nodes", snap["Nodes"].as_array().map(|a| a.as_slice()).unwrap_or_default())?;
        for kind in ["secrets", "configs"] {
            let mut metas = Vec::new();
            let mut ids = HashSet::new();
            for o in snap[kind].as_array().cloned().unwrap_or_default() {
                let id = o["ID"].as_str().unwrap_or_default().to_string();
                let data = base64::engine::general_purpose::STANDARD.decode(o["_data"].as_str().unwrap_or_default())?;
                let path = kind_dir(kind).join(format!("{}.data", id));
                fs::create_dir_all(kind_dir(kind))?;
                write_data(&path, &data, &s)?;
                fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
                ids.insert(format!("{}.data", id));
                metas.push(public(&o));
            }
            replace_kind(kind, &metas)?;
            for e in fs::read_dir(kind_dir(kind))?.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.ends_with(".data") && !ids.contains(&name) {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        save_state(&s)?;
    }
    for n in network::list()? {
        if n.driver == "overlay" && !nets.iter().any(|x| x.id == n.id) {
            let _ = network::remove_replica(&n.name);
        }
    }
    Ok(())
}

fn local_statuses() -> serde_json::Map<String, Value> {
    let mut statuses = serde_json::Map::new();
    if let Ok(rd) = fs::read_dir(kind_dir("local")) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let (Some(id), Ok(l)) = (name.strip_suffix(".json"), util::read_json::<Value>(&e.path())) {
                statuses.insert(id.to_string(), l["Status"].clone());
            }
        }
    }
    statuses
}

fn manager_candidates(s: &Value) -> Vec<String> {
    let me = s["NodeID"].as_str().unwrap_or_default();
    let mut out: Vec<String> = s["Manager"].as_str().filter(|m| !m.is_empty()).map(|m| vec![m.to_string()]).unwrap_or_default();
    for n in manager_nodes(&read_all("nodes")) {
        let a = manager_addr(n);
        if n["ID"] != me && !out.contains(&a) {
            out.push(a);
        }
    }
    out
}

fn set_state(f: impl FnOnce(&mut Value)) -> Result<()> {
    let _l = lock()?;
    let mut s = require()?;
    let before = s.clone();
    f(&mut s);
    if s != before {
        save_state(&s)?;
    }
    Ok(())
}

fn agent_sync() -> Result<bool> {
    let s = require()?;
    let manager = !worker_state(&s);
    let tls = local_tls("swarm-manager")?;
    let body = json!({
        "NodeID": s["NodeID"],
        "Rev": s["_rev"],
        "Term": if manager { term() } else { 0 },
        "Statuses": local_statuses(),
        "Description": self_description(),
        "PublicKey": local_spki(),
        "CertRole": swarm_ca::cert_role(&local_cert()),
        "CADigest": bundle_digest(&local_ca()),
        "CSR": local_csr(),
    });
    for addr in manager_candidates(&s) {
        let Ok(resp) = crate::swarm_rpc::call(&addr, Some(&tls), "sync", body.clone()) else { continue };
        if let Some(r) = resp["Redirect"].as_str() {
            if !r.is_empty() && r != addr {
                set_state(|s| s["Manager"] = json!(r))?;
                return Ok(true);
            }
            continue;
        }
        if let (Some(cert), Some(ca)) = (resp["Cert"].as_str(), resp["CACert"].as_str()) {
            write_certs(ca, cert, None)?;
        }
        let leader = resp["Leader"].as_str().unwrap_or_default().to_string();
        let rterm = resp["Term"].as_u64().unwrap_or(0);
        let role = resp["Role"].as_str().unwrap_or("worker").to_string();
        set_state(|s| {
            s["Manager"] = json!(addr);
            s["ManagerNodeID"] = json!(leader);
            if role == "manager" {
                s["Role"] = json!("manager");
                if s["ListenAddr"].is_null() {
                    s["ListenAddr"] = json!("0.0.0.0:2377");
                }
            } else {
                s["Role"] = json!("worker");
                if let Some(o) = s.as_object_mut() {
                    o.remove("JoinTokens");
                }
            }
        })?;
        if role == "manager" {
            if !heard_from(&leader, rterm)? {
                return Ok(false);
            }
        } else if manager {
            let _ = fs::remove_file(raft_path());
        }
        let snap = if resp["Replica"].is_object() { &resp["Replica"] } else { &resp["Snapshot"] };
        if snap.is_object() {
            apply_snapshot(snap, resp["Rev"].as_str().unwrap_or_default())?;
            kick_self();
            return Ok(true);
        }
        return Ok(false);
    }
    Ok(false)
}

fn agent_loop() {
    let mut deadline = election_timeout();
    while active() {
        let Ok(s) = require() else {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        };
        let manager = !worker_state(&s);
        if manager && is_leader() {
            std::thread::sleep(Duration::from_millis(300));
            continue;
        }
        let again = match agent_sync() {
            Ok(b) => b,
            Err(e) => {
                eprintln!("swarm sync: {:#}", e);
                false
            }
        };
        if manager && !is_leader() && raft().is_ok_and(|r| age_nanos(&r["LeaderSeen"]) > deadline) {
            campaign();
            deadline = election_timeout();
        }
        if !again {
            std::thread::sleep(Duration::from_millis(if manager { 300 } else { 1000 }));
        }
    }
}

fn write_local(t: &Value) -> Result<()> {
    let id = t["ID"].as_str().unwrap_or_default();
    util::write_json(&kind_dir("local").join(format!("{}.json", id)), &json!({"Status": t["Status"]}))?;
    let _l = lock()?;
    if let Ok(mut cached) = util::read_json::<Value>(&kind_dir("tasks").join(format!("{}.json", id))) {
        cached["Status"] = t["Status"].clone();
        write_obj_quiet("tasks", &cached)?;
    }
    Ok(())
}

fn worker_reconcile() -> Result<()> {
    let state = require()?;
    let me = state["NodeID"].as_str().unwrap_or_default().to_string();
    let tasks = read_all("tasks");
    let mine: HashMap<String, &Value> = tasks.iter().filter(|t| t["NodeID"] == me.as_str()).map(|t| (t["ID"].as_str().unwrap_or_default().to_string(), t)).collect();
    fs::create_dir_all(kind_dir("local"))?;
    for e in fs::read_dir(kind_dir("local"))?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(id) = name.strip_suffix(".json") else { continue };
        if mine.contains_key(id) {
            continue;
        }
        if let Ok(l) = util::read_json::<Value>(&e.path()) {
            if let Some(c) = task_container(&l) {
                let _ = ops::remove(&c, true, false);
            }
        }
        let _ = fs::remove_file(e.path());
        let _ = image::remove_tree(&kind_dir("run").join(id));
    }
    for (id, t) in mine {
        let local: Option<Value> = util::read_json(&kind_dir("local").join(format!("{}.json", id))).ok();
        match local {
            None => {
                if !live_task(t) || t["Status"]["State"] == "pending" {
                    continue;
                }
                let Ok(svc) = util::read_json::<Value>(&kind_dir("services").join(format!("{}.json", t["ServiceID"].as_str().unwrap_or_default()))) else { continue };
                let mut lt = t.clone();
                set_status(&mut lt, "preparing", "preparing", "");
                write_local(&lt)?;
                match start_task(&svc, &lt, &state) {
                    Ok(c) => {
                        lt["Status"]["ContainerStatus"] = json!({"ContainerID": c.id, "PID": c.state.pid, "ExitCode": 0});
                        set_status(&mut lt, "starting", "starting", "");
                        observe(&mut lt);
                    }
                    Err(e) => set_status(&mut lt, "rejected", "preparing", &crate::runtime::error_message(&e)),
                }
                write_local(&lt)?;
            }
            Some(l) => {
                let mut lt = t.clone();
                lt["Status"] = l["Status"].clone();
                if observe(&mut lt) {
                    write_local(&lt)?;
                }
                if t["DesiredState"] == "shutdown" {
                    if let Some(c) = task_container(&lt).filter(|c| c.running()) {
                        if stopping().lock().unwrap().insert(c.id.clone()) {
                            std::thread::spawn(move || {
                                let _ = ops::stop(&c, c.spec.stop_timeout, None);
                                stopping().lock().unwrap().remove(&c.id);
                                kick_self();
                            });
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn worker_tick() -> Result<()> {
    sync_overlay();
    worker_reconcile()?;
    sync_ingress();
    sync_vips();
    Ok(())
}

pub fn task_lookup(name: &str, networks: &[String]) -> Option<Vec<Ipv4Addr>> {
    if !active() {
        return None;
    }
    let name = name.to_ascii_lowercase();
    let services = read_all("services");
    let svc = services.iter().find(|s| {
        let n = s["Spec"]["Name"].as_str().unwrap_or_default().to_ascii_lowercase();
        if name == format!("tasks.{}", n) {
            return true;
        }
        if vip_mode(&s["Spec"]) {
            return false;
        }
        name == n
            || s["Spec"]["TaskTemplate"]["Networks"].as_array().map(|a| a.iter().any(|x| x["Aliases"].as_array().map(|l| l.iter().any(|v| v.as_str().map(|v| v.eq_ignore_ascii_case(&name)).unwrap_or(false))).unwrap_or(false))).unwrap_or(false)
    })?;
    let nets: Vec<network::Network> = networks.iter().filter_map(|n| network::find(n).ok()).filter(|n| n.driver == "overlay" && !n.ingress).collect();
    let ips: Vec<Ipv4Addr> = read_all("tasks")
        .iter()
        .filter(|t| t["ServiceID"] == svc["ID"] && t["DesiredState"] == "running" && t["Status"]["State"] == "running")
        .flat_map(|t| nets.iter().filter_map(|n| attachment_ip(t, &n.id)).collect::<Vec<_>>())
        .collect();
    (!ips.is_empty()).then_some(ips)
}

fn my_overlay_ips() -> BTreeMap<String, Ipv4Addr> {
    let Ok(s) = require() else { return BTreeMap::new() };
    let me: Value = util::read_json(&kind_dir("nodes").join(format!("{}.json", s["NodeID"].as_str().unwrap_or_default()))).unwrap_or(Value::Null);
    me["_ips"].as_object().map(|m| m.iter().filter_map(|(k, v)| v.as_str().and_then(|v| v.parse().ok()).map(|ip| (k.clone(), ip))).collect()).unwrap_or_default()
}

type Endpoints = HashSet<(Ipv4Addr, Ipv4Addr)>;
type OverlayState = (HashMap<String, Endpoints>, HashSet<(String, Ipv4Addr)>);

fn overlay_state() -> &'static Mutex<OverlayState> {
    static S: OnceLock<Mutex<OverlayState>> = OnceLock::new();
    S.get_or_init(|| Mutex::new((HashMap::new(), HashSet::new())))
}

fn sync_overlay() {
    let Ok(s) = require() else { return };
    let me = s["NodeID"].as_str().unwrap_or_default().to_string();
    let nodes = read_all("nodes");
    if !nodes.iter().any(|n| n["ID"] == me.as_str()) {
        return;
    }
    let peers: HashMap<String, Ipv4Addr> = nodes.iter().filter(|n| n["ID"] != me.as_str()).filter_map(|n| Some((n["ID"].as_str()?.to_string(), n["Status"]["Addr"].as_str()?.parse().ok()?))).collect();
    let my_ips = my_overlay_ips();
    let tasks = read_all("tasks");
    let port = s["DataPathPort"].as_u64().filter(|p| *p > 0).unwrap_or(4789) as u16;
    let Ok(nets) = network::list() else { return };
    let res = crate::rootless::in_bridge_netns(|| {
        let mut nl = crate::netlink::Netlink::open()?;
        let mut st = overlay_state().lock().unwrap();
        for n in nets.iter().filter(|n| n.driver == "overlay") {
            let idx = network::ensure_bridge_index(n)?;
            if let Some(ip) = my_ips.get(&n.id) {
                if st.1.insert((n.bridge.clone(), *ip)) {
                    nl.set_mac(idx, network::mac_for(*ip))?;
                    let _ = nl.add_addr(idx, *ip, n.prefix().1);
                }
            }
            if peers.is_empty() {
                continue;
            }
            let vx = n.vxlan_name();
            if !st.0.contains_key(&vx) || crate::netlink::if_index(&vx).is_none() {
                if let Some(old) = crate::netlink::if_index(&vx) {
                    nl.delete_link(old)?;
                }
                nl.create_vxlan(&vx, n.vni().unwrap_or(4096), port, idx, n.mtu())?;
                let vidx = crate::netlink::if_index(&vx).ok_or_else(|| anyhow!("vxlan device {} missing", vx))?;
                nl.set_up(vidx)?;
                st.0.insert(vx.clone(), HashSet::new());
            }
            let vidx = crate::netlink::if_index(&vx).ok_or_else(|| anyhow!("vxlan device {} missing", vx))?;
            let mut want: Endpoints = HashSet::new();
            for (nid, addr) in &peers {
                let node = nodes.iter().find(|x| x["ID"] == nid.as_str());
                if let Some(ip) = node.and_then(|x| x["_ips"][&n.id].as_str()).and_then(|v| v.parse().ok()) {
                    want.insert((ip, *addr));
                }
            }
            for t in tasks.iter().filter(|t| !terminal(t["Status"]["State"].as_str().unwrap_or_default())) {
                if let (Some(addr), Some(ip)) = (peers.get(t["NodeID"].as_str().unwrap_or_default()), attachment_ip(t, &n.id)) {
                    want.insert((ip, *addr));
                }
            }
            let have = st.0.get_mut(&vx).expect("vxlan state present");
            for (ip, addr) in have.difference(&want) {
                let _ = nl.set_neighbor(false, vidx, *ip, network::mac_for(*ip));
                let _ = nl.set_fdb(false, vidx, network::mac_for(*ip), *addr);
            }
            for (ip, addr) in want.difference(have) {
                nl.set_neighbor(true, vidx, *ip, network::mac_for(*ip))?;
                nl.set_fdb(true, vidx, network::mac_for(*ip), *addr)?;
            }
            *have = want;
        }
        Ok(())
    });
    if res.is_ok() {
        let encrypted: Vec<u32> = nets.iter().filter(|n| n.driver == "overlay" && n.options.contains_key("encrypted")).filter_map(|n| n.vni()).collect();
        let me_addr: Option<Ipv4Addr> = s["AdvertiseAddr"].as_str().and_then(|a| a.parse().ok());
        let keys: Vec<String> = ["DataPathKey", "DataPathKeyNext", "DataPathKeyPrev"].iter().filter_map(|k| s[*k].as_str().filter(|v| !v.is_empty()).map(String::from)).collect();
        if let Some(me_addr) = me_addr {
            let mut addrs: Vec<Ipv4Addr> = peers.values().copied().collect();
            addrs.sort();
            if let Err(e) = crate::rootless::in_bridge_netns(|| sync_ipsec(me_addr, if encrypted.is_empty() || keys.is_empty() { &[] } else { &addrs }, &encrypted, &keys, port)) {
                eprintln!("swarm overlay encryption: {:#}", e);
            }
        }
    }
    if let Err(e) = res {
        eprintln!("swarm overlay: {:#}", e);
    }
}

const NO_LEADER: &str = "rpc error: code = Unknown desc = The swarm does not have a leader. It's possible that too few managers are online. Make sure more than half of the managers are online.";
const LEADER_LEASE: i64 = 5 * NS;
const QUORUM_LEASE: i64 = 6 * NS;

fn raft_path() -> PathBuf {
    dir().join("raft.json")
}

fn raft() -> Result<Value> {
    Ok(util::read_json_optional(&raft_path())?.unwrap_or_else(|| json!({})))
}

fn update_raft<T>(f: impl FnOnce(&mut Value) -> T) -> Result<T> {
    let _l = util::lock_file(&dir().join("raft.lock"))?;
    let mut r = raft()?;
    let out = f(&mut r);
    util::write_json(&raft_path(), &r)?;
    Ok(out)
}

fn term_of(r: &Value) -> u64 {
    r["Term"].as_u64().unwrap_or(0)
}

fn term() -> u64 {
    raft().map(|r| term_of(&r)).unwrap_or(0)
}

fn parse_rev(r: &str) -> (u64, u64) {
    let (t, s) = r.trim().split_once(':').unwrap_or(("0", "0"));
    (t.parse().unwrap_or(0), s.parse().unwrap_or(0))
}

fn applied_rev() -> Result<(u64, u64)> {
    Ok(own_rev()?.max(parse_rev(require()?["_rev"].as_str().unwrap_or_default())))
}

fn is_leader() -> bool {
    match (require(), raft()) {
        (Ok(s), Ok(r)) if !worker_state(&s) => r["Leader"] == s["NodeID"],
        _ => false,
    }
}

fn leads(led: u64) -> bool {
    is_leader() && term() == led
}

fn leader_id() -> Option<String> {
    let s = require().ok()?;
    let r = raft().ok()?;
    let l = r["Leader"].as_str().filter(|l| !l.is_empty())?.to_string();
    (l == s["NodeID"].as_str().unwrap_or_default() || age_nanos(&r["LeaderSeen"]) < LEADER_LEASE).then_some(l)
}

fn manager_addr(n: &Value) -> String {
    format!("{}:2377", n["Status"]["Addr"].as_str().unwrap_or_default())
}

fn node_addr(id: &str) -> Option<String> {
    util::read_json::<Value>(&kind_dir("nodes").join(format!("{}.json", id))).ok().map(|n| manager_addr(&n))
}

fn manager_nodes(nodes: &[Value]) -> Vec<&Value> {
    nodes.iter().filter(|n| n["Spec"]["Role"] == "manager").collect()
}

fn node_view(n: &Value, leader: &str) -> Value {
    let mut v = public(n);
    if n["Spec"]["Role"] == "manager" {
        let mut ms = json!({"Reachability": if node_ready(n) { "reachable" } else { "unreachable" }, "Addr": manager_addr(n)});
        if n["ID"] == leader {
            ms["Leader"] = json!(true);
        }
        v["ManagerStatus"] = ms;
    } else if let Some(o) = v.as_object_mut() {
        o.remove("ManagerStatus");
    }
    v
}

pub fn forward(method: &str, args: Value) -> Result<Option<Value>> {
    let s = require_manager()?;
    let leader = leader_id().ok_or_else(|| err(503, NO_LEADER))?;
    if leader == s["NodeID"].as_str().unwrap_or_default() {
        return Ok(None);
    }
    let addr = node_addr(&leader).ok_or_else(|| err(503, NO_LEADER))?;
    let r = crate::swarm_rpc::call(&addr, Some(&local_tls("swarm-manager")?), "api", json!({"Method": method, "Args": args}))?;
    let (want_term, want_seq) = parse_rev(r["Rev"].as_str().unwrap_or_default());
    for _ in 0..60 {
        let (t, q) = parse_rev(require()?["_rev"].as_str().unwrap_or_default());
        if t > want_term || (t == want_term && q >= want_seq) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(Some(r["Result"].clone()))
}

pub fn networks_changed() -> Result<()> {
    let _l = lock_as_leader()?;
    bump_rev()
}

fn replicated(mgrs: &[&Value], me: &str, rev: (u64, u64), patient: bool) -> bool {
    let acked = mgrs.iter().filter(|n| n["ID"] == me || parse_rev(n["_rev"].as_str().unwrap_or_default()) >= rev).count();
    let ready = mgrs.iter().filter(|n| n["ID"] == me || age_nanos(&n["_lastSeen"]) < QUORUM_LEASE).count();
    acked > mgrs.len() / 2 && (acked >= ready || !patient)
}

pub fn commit() -> Result<()> {
    let me = require()?["NodeID"].as_str().unwrap_or_default().to_string();
    let rev = own_rev()?;
    let start = std::time::Instant::now();
    loop {
        let nodes = read_all("nodes");
        let done = replicated(&manager_nodes(&nodes), &me, rev, start.elapsed() < Duration::from_secs(1));
        if !leads(rev.0) {
            return Err(err(503, NO_LEADER));
        }
        if done {
            return Ok(());
        }
        if start.elapsed() > Duration::from_secs(5) {
            return Err(err(503, NO_LEADER));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn handle_api(body: &Value) -> Result<Value> {
    let a = &body["Args"];
    let st = |i: usize| a[i].as_str().unwrap_or_default().to_string();
    let result = match body["Method"].as_str().unwrap_or_default() {
        "update" => update(a[0].as_u64(), &a[1], a[2].as_bool().unwrap_or(false), a[3].as_bool().unwrap_or(false), a[4].as_bool().unwrap_or(false)).map(|_| Value::Null),
        "node_update" => node_update(&st(0), a[1].as_u64(), &a[2]).map(|_| Value::Null),
        "node_remove" => node_remove(&st(0), a[1].as_bool().unwrap_or(false)).map(|_| Value::Null),
        "service_create" => service_create(&a[0]),
        "service_update" => service_update(&st(0), a[1].as_u64(), &a[2], a[3].as_bool().unwrap_or(false)),
        "service_remove" => service_remove(&st(0)).map(|_| Value::Null),
        "secret_create" => secret_create(&st(0), &a[1]),
        "secret_update" => secret_update(&st(0), &st(1), a[2].as_u64(), &a[3]).map(|_| Value::Null),
        "secret_remove" => secret_remove(&st(0), &st(1)).map(|_| Value::Null),
        "network_create" => network::create(&st(0), serde_json::from_value(a[1].clone())?).and_then(|n| Ok(serde_json::to_value(n)?)),
        "network_remove" => network::remove(&st(0)).map(|_| Value::Null),
        m => Err(err(400, format!("unknown swarm api {}", m))),
    }?;
    Ok(json!({"Result": result, "Rev": current_rev()}))
}

fn shared_state(s: &Value) -> Value {
    let mut v = s.clone();
    if let Some(o) = v.as_object_mut() {
        for k in ["NodeID", "AdvertiseAddr", "ListenAddr", "Role", "Manager", "ManagerNodeID", "_rev"] {
            o.remove(k);
        }
    }
    v
}

fn replica(s: &Value) -> Result<Value> {
    use base64::Engine;
    let nets: Vec<network::Network> = network::list()?.into_iter().filter(|n| n.driver == "overlay").collect();
    let leases: serde_json::Map<String, Value> = nets.iter().map(|n| (n.name.clone(), serde_json::to_value(network::leases_of(n)).unwrap_or_default())).collect();
    let mut out = json!({
        "State": shared_state(s),
        "Services": read_all("services"),
        "Tasks": read_all("tasks"),
        "Nodes": read_all("nodes"),
        "Networks": serde_json::to_value(&nets)?,
        "Leases": leases,
    });
    for kind in ["secrets", "configs"] {
        let mut items = Vec::new();
        for mut o in read_all(kind) {
            let data = read_sealed(&kind_dir(kind).join(format!("{}.data", o["ID"].as_str().unwrap_or_default()))).unwrap_or_default();
            o["_data"] = json!(base64::engine::general_purpose::STANDARD.encode(data));
            items.push(o);
        }
        out[kind] = Value::Array(items);
    }
    Ok(out)
}

fn heard_from(leader: &str, led: u64) -> Result<bool> {
    update_raft(|r| {
        if led < term_of(r) {
            return false;
        }
        if led > term_of(r) {
            r["Term"] = json!(led);
            r["VotedFor"] = json!("");
        }
        r["Leader"] = json!(leader);
        r["LeaderSeen"] = json!(now());
        true
    })
}

fn candidacy(me: &str) -> Result<u64> {
    update_raft(|r| {
        let new_term = term_of(r) + 1;
        *r = json!({"Term": new_term, "VotedFor": me, "Leader": "", "LeaderSeen": now()});
        new_term
    })
}

fn become_leader(new_term: u64) -> Result<()> {
    let l = lock()?;
    let me = require()?["NodeID"].as_str().unwrap_or_default().to_string();
    let (_, seq) = applied_rev()?;
    update_raft(|r| {
        if term_of(r) != new_term || r["VotedFor"] != me.as_str() {
            return Err(err(503, NO_LEADER));
        }
        util::write_atomic(&rev_path(), format!("{}:{}", new_term, seq).as_bytes())?;
        r["Leader"] = json!(me);
        r["LeaderSeen"] = json!(now());
        Ok(())
    })??;
    for t in read_all("tasks") {
        if t["NodeID"] == me.as_str() {
            let _ = write_obj_quiet("tasks", &with_local_status(&t));
        }
    }
    let _ = image::remove_tree(&kind_dir("local"));
    let t = now();
    for mut n in read_all("nodes") {
        n["_lastSeen"] = json!(t);
        if n["ID"] == me.as_str() {
            n["Status"]["State"] = json!("ready");
        }
        let _ = write_obj_quiet("nodes", &n);
    }
    bump_rev()?;
    drop(l);
    kick();
    Ok(())
}

fn step_down(new_term: Option<u64>) {
    let Ok(s) = require() else { return };
    let me = s["NodeID"].as_str().unwrap_or_default().to_string();
    let was_leader = update_raft(|r| {
        let was_leader = r["Leader"] == me.as_str();
        if let Some(t) = new_term.filter(|t| *t > term_of(r)) {
            r["Term"] = json!(t);
            r["VotedFor"] = json!("");
            r["Leader"] = json!("");
        }
        if was_leader {
            r["Leader"] = json!("");
        }
        was_leader
    });
    if !matches!(was_leader, Ok(true)) {
        return;
    }
    if let (Ok(_l), Ok(mut s)) = (lock(), require()) {
        let _ = fs::create_dir_all(kind_dir("local"));
        for t in read_all("tasks") {
            let lp = kind_dir("local").join(format!("{}.json", t["ID"].as_str().unwrap_or_default()));
            if t["NodeID"] == me.as_str() && !lp.exists() {
                let _ = util::write_json(&lp, &json!({"Status": t["Status"]}));
            }
        }
        if let Ok((t, seq)) = applied_rev() {
            s["_rev"] = json!(format!("{}:{}", t, seq));
        }
        let _ = save_state(&s);
    }
}

fn check_quorum() {
    let Ok(s) = require() else { return };
    let me = s["NodeID"].as_str().unwrap_or_default();
    let nodes = read_all("nodes");
    let mgrs = manager_nodes(&nodes);
    if mgrs.len() <= 1 {
        return;
    }
    let alive = mgrs.iter().filter(|n| n["ID"] == me || age_nanos(&n["_lastSeen"]) < QUORUM_LEASE).count();
    if alive < mgrs.len() / 2 + 1 {
        step_down(None);
    }
}

fn election_timeout() -> i64 {
    let mut b = [0u8; 2];
    let _ = fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b));
    (2000 + (u16::from_le_bytes(b) % 2000) as i64) * 1_000_000
}

fn campaign() {
    let Ok(s) = require() else { return };
    let me = s["NodeID"].as_str().unwrap_or_default().to_string();
    let nodes = read_all("nodes");
    let mgrs = manager_nodes(&nodes);
    if !mgrs.iter().any(|n| n["ID"] == me.as_str()) {
        return;
    }
    let Ok(new_term) = candidacy(&me) else { return };
    let Ok((rt, rs)) = applied_rev() else { return };
    let Ok(tls) = local_tls("swarm-manager") else { return };
    let quorum = mgrs.len() / 2 + 1;
    let peers: Vec<String> = mgrs.iter().filter(|n| n["ID"] != me.as_str()).map(|n| manager_addr(n)).collect();
    let body = json!({"Term": new_term, "CandidateID": me, "RevTerm": rt, "RevSeq": rs});
    let replies: Vec<Value> = std::thread::scope(|scope| {
        let hs: Vec<_> = peers.iter().map(|a| scope.spawn(|| crate::swarm_rpc::call(a, Some(&tls), "vote", body.clone()).ok())).collect();
        hs.into_iter().filter_map(|h| h.join().ok().flatten()).collect()
    });
    if let Some(t) = replies.iter().filter_map(|r| r["Term"].as_u64()).max().filter(|t| *t > new_term) {
        step_down(Some(t));
        return;
    }
    let votes = 1 + replies.iter().filter(|r| r["Granted"].as_bool().unwrap_or(false)).count();
    if votes >= quorum {
        if let Err(e) = become_leader(new_term) {
            eprintln!("swarm election in term {}: {:#}", new_term, e);
        }
    }
}

fn handle_vote(body: &Value) -> Result<Value> {
    let cand = body["CandidateID"].as_str().unwrap_or_default().to_string();
    let t = body["Term"].as_u64().unwrap_or(0);
    let cur = term();
    let member = util::read_json::<Value>(&kind_dir("nodes").join(format!("{}.json", cand))).map(|n| n["Spec"]["Role"] == "manager").unwrap_or(false);
    if t < cur || !member {
        return Ok(json!({"Term": cur, "Granted": false}));
    }
    if t > cur {
        step_down(Some(t));
    }
    let applied = applied_rev()?;
    let cand_rev = (body["RevTerm"].as_u64().unwrap_or(0), body["RevSeq"].as_u64().unwrap_or(0));
    let granted = update_raft(|r| {
        let voted = r["VotedFor"].as_str().unwrap_or_default();
        let granted = term_of(r) == t && (voted.is_empty() || voted == cand) && cand_rev >= applied;
        if granted {
            r["VotedFor"] = json!(cand);
            r["LeaderSeen"] = json!(now());
        }
        granted
    })?;
    Ok(json!({"Term": term(), "Granted": granted}))
}

const IPSEC_REQID: &str = "0xfd0c";
const ENC_CHAIN: &str = "FAST-DOCKER-SWARM-ENC";
const ENC_MARK_CHAIN: &str = "FAST-DOCKER-SWARM-ENC-MARK";
const IPSEC_MARK: &str = "0xd0c4e3";
const KEY_PHASE_MAX: i64 = 30 * NS;

fn ipsec_state() -> &'static Mutex<String> {
    static S: OnceLock<Mutex<String>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(String::new()))
}

fn run_ip(args: &[&str]) -> Result<()> {
    let out = std::process::Command::new("ip").args(args).output().map_err(|e| anyhow!("ip: {}", e))?;
    if !out.status.success() {
        return Err(anyhow!("ip {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(())
}

fn sa_params(key: &str, src: Ipv4Addr, dst: Ipv4Addr) -> (String, String) {
    let d = <sha2::Sha256 as sha2::Digest>::digest(format!("{}|{}|{}", key, src, dst).as_bytes());
    let spi = (u32::from_be_bytes([d[0], d[1], d[2], d[3]]) | 0x1000_0000) & 0x7fff_ffff;
    (format!("0x{:08x}", spi), format!("0x{}", hex::encode(&d[4..24])))
}

type SaSet = BTreeSet<(String, String, String, String)>;

fn ipsec_sas() -> &'static Mutex<Option<SaSet>> {
    static S: OnceLock<Mutex<Option<SaSet>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(None))
}

fn sync_ipsec(me: Ipv4Addr, peers: &[Ipv4Addr], vnis: &[u32], keys: &[String], port: u16) -> Result<()> {
    let fingerprint = format!("{}|{:?}|{:?}|{:?}|{}", me, peers, vnis, keys, port);
    let mut last = ipsec_state().lock().unwrap();
    if *last == fingerprint {
        return Ok(());
    }
    let port_s = port.to_string();
    let me_s = me.to_string();
    let mut want: SaSet = BTreeSet::new();
    if let Some(primary) = keys.first() {
        for peer in peers {
            let peer_s = peer.to_string();
            let (spi, k) = sa_params(primary, me, *peer);
            want.insert((me_s.clone(), peer_s.clone(), spi, k));
            for key in keys {
                let (spi, k) = sa_params(key, *peer, me);
                want.insert((peer_s.clone(), me_s.clone(), spi, k));
            }
        }
    }
    let mut sas = ipsec_sas().lock().unwrap();
    let have = match sas.take() {
        Some(h) => h,
        None => {
            let _ = run_ip(&["xfrm", "state", "deleteall", "reqid", IPSEC_REQID]);
            let _ = run_ip(&["xfrm", "policy", "deleteall", "dir", "out"]);
            BTreeSet::new()
        }
    };
    let outbound = |set: &SaSet| -> BTreeSet<String> { set.iter().filter(|(src, ..)| *src == me_s).map(|(_, dst, ..)| dst.clone()).collect() };
    for (src, dst, spi, k) in want.difference(&have) {
        if *src == me_s {
            let stale: Vec<&(String, String, String, String)> = have.iter().filter(|(s2, d2, ..)| s2 == src && d2 == dst).collect();
            for (s2, d2, spi2, _) in stale {
                let _ = run_ip(&["xfrm", "state", "delete", "src", s2, "dst", d2, "proto", "esp", "spi", spi2]);
            }
        }
        run_ip(&["xfrm", "state", "add", "src", src, "dst", dst, "proto", "esp", "spi", spi, "reqid", IPSEC_REQID, "mode", "transport", "aead", "rfc4106(gcm(aes))", k, "128"])?;
    }
    for (src, dst, spi, _) in have.difference(&want) {
        if *src != me_s || !want.iter().any(|(s2, d2, ..)| s2 == src && d2 == dst) {
            let _ = run_ip(&["xfrm", "state", "delete", "src", src, "dst", dst, "proto", "esp", "spi", spi]);
        }
    }
    for dst in outbound(&want) {
        run_ip(&["xfrm", "policy", "update", "src", &format!("{}/32", me_s), "dst", &format!("{}/32", dst), "proto", "udp", "dport", &port_s, "dir", "out", "mark", IPSEC_MARK, "mask", "0xffffffff", "tmpl", "src", &me_s, "dst", &dst, "proto", "esp", "reqid", IPSEC_REQID, "mode", "transport"])?;
    }
    for dst in outbound(&have) {
        if !outbound(&want).contains(&dst) {
            let _ = run_ip(&["xfrm", "policy", "delete", "src", &format!("{}/32", me_s), "dst", &format!("{}/32", dst), "proto", "udp", "dport", &port_s, "dir", "out", "mark", IPSEC_MARK, "mask", "0xffffffff"]);
        }
    }
    *sas = Some(want);
    let ipt = |args: &[&str]| network::run_iptables(args);
    for (table, hook, chain) in [("filter", "INPUT", ENC_CHAIN), ("mangle", "OUTPUT", ENC_MARK_CHAIN)] {
        if !ipt(&["-t", table, "-L", chain, "-n"])? {
            ipt(&["-t", table, "-N", chain])?;
        }
        ipt(&["-t", table, "-F", chain])?;
        if !ipt(&["-t", table, "-C", hook, "-p", "udp", "--dport", &port_s, "-j", chain])? {
            ipt(&["-t", table, "-I", hook, "-p", "udp", "--dport", &port_s, "-j", chain])?;
        }
    }
    for vni in vnis {
        let m = format!("0>>22&0x3C@12>>8={}", vni);
        ipt(&["-A", ENC_CHAIN, "-m", "policy", "--dir", "in", "--pol", "none", "-m", "u32", "--u32", &m, "-j", "DROP"])?;
        ipt(&["-t", "mangle", "-A", ENC_MARK_CHAIN, "-m", "u32", "--u32", &m, "-j", "MARK", "--set-mark", IPSEC_MARK])?;
    }
    *last = fingerprint;
    Ok(())
}

fn datapath_key_interval() -> i64 {
    std::env::var("FAST_DOCKER_DATAPATH_KEY_INTERVAL").ok().and_then(|v| v.parse::<i64>().ok()).filter(|v| *v > 0).map(|v| v * NS).unwrap_or(12 * 3600 * NS)
}

fn rotate_datapath_keys(state: &mut Value) -> Result<()> {
    let interval = datapath_key_interval();
    let phase = KEY_PHASE_MAX.min(interval / 2);
    let present = |s: &Value, k: &str| s[k].as_str().map(|v| !v.is_empty()).unwrap_or(false);
    let before = state.clone();
    if !present(state, "DataPathKey") {
        state["DataPathKey"] = json!(util::random_id());
        state["_dpKeyAt"] = json!(now());
    }
    if state["_dpKeyAt"].is_null() {
        state["_dpKeyAt"] = json!(now());
    }
    if present(state, "DataPathKeyPrev") && age_nanos(&state["_dpPrevAt"]) > phase {
        state["DataPathKeyPrev"] = Value::Null;
    }
    if present(state, "DataPathKeyNext") && age_nanos(&state["_dpNextAt"]) > phase {
        state["DataPathKeyPrev"] = state["DataPathKey"].clone();
        state["DataPathKey"] = state["DataPathKeyNext"].clone();
        state["DataPathKeyNext"] = Value::Null;
        state["_dpKeyAt"] = json!(now());
        state["_dpPrevAt"] = json!(now());
    } else if !present(state, "DataPathKeyNext") && !present(state, "DataPathKeyPrev") && age_nanos(&state["_dpKeyAt"]) > interval {
        state["DataPathKeyNext"] = json!(util::random_id());
        state["_dpNextAt"] = json!(now());
    }
    if *state != before {
        bump_rev()?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "bug_pbt/swarm_consensus.rs"]
mod bug_pbt;
