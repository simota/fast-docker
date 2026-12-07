use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

const CT: &str = "application/vnd.docker.plugins.v1.2+json";

#[derive(Clone, Debug)]
pub enum Addr {
    Unix(PathBuf),
    Tcp(String),
}

#[derive(Clone, Debug)]
pub struct Client {
    pub name: String,
    pub addr: Addr,
}

fn http_post(addr: &Addr, path: &str, body: &[u8], timeout: Duration) -> Result<(u16, Vec<u8>)> {
    let req = format!(
        "POST {} HTTP/1.1\r\nHost: plugin\r\nAccept: {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        path,
        CT,
        CT,
        body.len()
    );
    let mut stream: Box<dyn ReadWrite> = match addr {
        Addr::Unix(p) => {
            let s = UnixStream::connect(p).with_context(|| format!("dial plugin socket {}", p.display()))?;
            s.set_read_timeout(Some(timeout))?;
            Box::new(s)
        }
        Addr::Tcp(a) => {
            let s = std::net::TcpStream::connect(a).with_context(|| format!("dial plugin {}", a))?;
            s.set_read_timeout(Some(timeout))?;
            Box::new(s)
        }
    };
    stream.write_all(req.as_bytes())?;
    stream.write_all(body)?;
    let mut r = BufReader::new(stream);
    let mut status = String::new();
    r.read_line(&mut status)?;
    let code: u16 = status.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or_else(|| anyhow!("bad plugin response"))?;
    let mut len: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 {
            break;
        }
        let t = h.trim_end();
        if t.is_empty() {
            break;
        }
        if let Some((k, v)) = t.split_once(':') {
            match k.trim().to_ascii_lowercase().as_str() {
                "content-length" => len = v.trim().parse().ok(),
                "transfer-encoding" => chunked = v.to_ascii_lowercase().contains("chunked"),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    if chunked {
        loop {
            let mut sz = String::new();
            r.read_line(&mut sz)?;
            let n = usize::from_str_radix(sz.trim().split(';').next().unwrap_or("0"), 16).unwrap_or(0);
            if n == 0 {
                break;
            }
            let mut b = vec![0u8; n];
            r.read_exact(&mut b)?;
            out.extend_from_slice(&b);
            let mut crlf = [0u8; 2];
            r.read_exact(&mut crlf)?;
        }
    } else if let Some(n) = len {
        out.resize(n, 0);
        r.read_exact(&mut out)?;
    } else {
        r.read_to_end(&mut out)?;
    }
    Ok((code, out))
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

impl Client {
    pub fn call(&self, method: &str, body: &Value) -> Result<Value> {
        let data = serde_json::to_vec(body)?;
        let mut last = None;
        for attempt in 0..5 {
            match http_post(&self.addr, &format!("/{}", method), &data, Duration::from_secs(60)) {
                Ok((code, resp)) => {
                    let v: Value = if resp.is_empty() { json!({}) } else { serde_json::from_slice(&resp).unwrap_or_else(|_| json!({"Err": String::from_utf8_lossy(&resp)})) };
                    if let Some(e) = v.get("Err").and_then(|e| e.as_str()).filter(|e| !e.is_empty()) {
                        bail!("{}: {}", self.name, e);
                    }
                    if code >= 400 {
                        bail!("{}: {} returned HTTP {}", self.name, method, code);
                    }
                    return Ok(v);
                }
                Err(e) => {
                    last = Some(e);
                    std::thread::sleep(Duration::from_millis(100 << attempt));
                }
            }
        }
        Err(last.unwrap_or_else(|| anyhow!("plugin {} unreachable", self.name)))
    }

    pub fn implements(&self) -> Result<Vec<String>> {
        let v = self.call("Plugin.Activate", &json!({}))?;
        Ok(v["Implements"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default())
    }
}

fn spec_dirs() -> Vec<PathBuf> {
    vec![PathBuf::from("/etc/docker/plugins"), PathBuf::from("/usr/lib/docker/plugins")]
}

fn socket_dirs() -> Vec<PathBuf> {
    let mut v = vec![PathBuf::from("/run/docker/plugins")];
    if crate::rootless::active() {
        v.insert(0, crate::rootless::runtime_dir().join("plugins"));
    }
    v
}

fn parse_addr(s: &str) -> Option<Addr> {
    let s = s.trim();
    if let Some(p) = s.strip_prefix("unix://") {
        return Some(Addr::Unix(PathBuf::from(p)));
    }
    if let Some(a) = s.strip_prefix("tcp://") {
        return Some(Addr::Tcp(a.trim_end_matches('/').to_string()));
    }
    if let Some(a) = s.strip_prefix("http://") {
        return Some(Addr::Tcp(a.trim_end_matches('/').to_string()));
    }
    None
}

fn legacy(name: &str) -> Option<Client> {
    for d in socket_dirs() {
        let p = d.join(format!("{}.sock", name));
        if p.exists() {
            return Some(Client { name: name.into(), addr: Addr::Unix(p) });
        }
        let p = d.join(name).join(format!("{}.sock", name));
        if p.exists() {
            return Some(Client { name: name.into(), addr: Addr::Unix(p) });
        }
    }
    for d in spec_dirs() {
        if let Ok(s) = fs::read_to_string(d.join(format!("{}.spec", name))) {
            if let Some(a) = parse_addr(&s) {
                return Some(Client { name: name.into(), addr: a });
            }
        }
        if let Ok(v) = util::read_json::<Value>(&d.join(format!("{}.json", name))) {
            if let Some(a) = v["Addr"].as_str().and_then(parse_addr) {
                return Some(Client { name: name.into(), addr: a });
            }
        }
    }
    None
}

pub fn get(name: &str, capability: &str) -> Result<Client> {
    if let Some(p) = crate::managed::find_enabled(name)? {
        if !p.implements(capability) {
            bail!("plugin {} does not implement {}", name, capability);
        }
        return Ok(p.client());
    }
    let c = legacy(name).ok_or_else(|| anyhow!("error looking up {} driver {}: plugin \"{}\" not found", capability.trim_end_matches("Driver").to_lowercase(), name, name))?;
    let imp = c.implements()?;
    if !imp.iter().any(|i| i == capability) {
        bail!("plugin {} does not implement {}", name, capability);
    }
    Ok(c)
}

pub fn legacy_names(capability: &str) -> Vec<String> {
    let mut out = Vec::new();
    for d in socket_dirs() {
        if let Ok(rd) = fs::read_dir(&d) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if let Some(stem) = n.strip_suffix(".sock") {
                    out.push(stem.to_string());
                }
            }
        }
    }
    for d in spec_dirs() {
        if let Ok(rd) = fs::read_dir(&d) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if let Some(stem) = n.strip_suffix(".spec").or_else(|| n.strip_suffix(".json")) {
                    out.push(stem.to_string());
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out.retain(|n| legacy(n).and_then(|c| c.implements().ok()).map(|i| i.iter().any(|x| x == capability)).unwrap_or(false));
    out
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct PluginVolume {
    pub name: String,
    pub mountpoint: String,
    pub status: Value,
}

pub fn volume_create(driver: &str, name: &str, opts: &std::collections::BTreeMap<String, String>) -> Result<()> {
    let c = get(driver, "VolumeDriver")?;
    c.call("VolumeDriver.Create", &json!({"Name": name, "Opts": opts}))?;
    Ok(())
}

pub fn volume_remove(driver: &str, name: &str) -> Result<()> {
    get(driver, "VolumeDriver")?.call("VolumeDriver.Remove", &json!({"Name": name}))?;
    Ok(())
}

pub fn volume_mount(driver: &str, name: &str, id: &str) -> Result<PathBuf> {
    let v = get(driver, "VolumeDriver")?.call("VolumeDriver.Mount", &json!({"Name": name, "ID": id}))?;
    let mp = v["Mountpoint"].as_str().filter(|m| !m.is_empty()).ok_or_else(|| anyhow!("{}: Mount returned no mountpoint", driver))?;
    Ok(crate::managed::host_path(driver, mp))
}

pub fn volume_unmount(driver: &str, name: &str, id: &str) -> Result<()> {
    get(driver, "VolumeDriver")?.call("VolumeDriver.Unmount", &json!({"Name": name, "ID": id}))?;
    Ok(())
}

pub fn volume_list(driver: &str) -> Result<Vec<PluginVolume>> {
    let v = get(driver, "VolumeDriver")?.call("VolumeDriver.List", &json!({}))?;
    Ok(v["Volumes"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|x| PluginVolume {
                    name: x["Name"].as_str().unwrap_or_default().to_string(),
                    mountpoint: x["Mountpoint"].as_str().unwrap_or_default().to_string(),
                    status: x["Status"].clone(),
                })
                .collect()
        })
        .unwrap_or_default())
}

pub fn volume_get(driver: &str, name: &str) -> Result<PluginVolume> {
    let v = get(driver, "VolumeDriver")?.call("VolumeDriver.Get", &json!({"Name": name}))?;
    Ok(PluginVolume {
        name: v["Volume"]["Name"].as_str().unwrap_or(name).to_string(),
        mountpoint: v["Volume"]["Mountpoint"].as_str().unwrap_or_default().to_string(),
        status: v["Volume"]["Status"].clone(),
    })
}
