use crate::reference::Reference;
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;

pub const MT_DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
pub const MT_DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
pub const MT_OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const MT_OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";

pub struct Registry {
    agent: ureq::Agent,
    scheme: &'static str,
    host: String,
    repository: String,
    token: Option<String>,
    basic: Option<String>,
}

pub type CredentialSource = std::sync::Arc<dyn Fn(&str) -> Option<String>>;

thread_local! {
    static CREDENTIALS: std::cell::RefCell<Option<CredentialSource>> = const { std::cell::RefCell::new(None) };
}

pub fn with_credentials<T>(source: CredentialSource, body: impl FnOnce() -> T) -> T {
    CREDENTIALS.with(|c| *c.borrow_mut() = Some(source));
    let out = body();
    CREDENTIALS.with(|c| *c.borrow_mut() = None);
    out
}

pub fn docker_config_auth(registry: &str) -> Option<String> {
    if let Some(auth) = CREDENTIALS.with(|c| c.borrow().clone()).and_then(|f| f(registry)) {
        return Some(auth);
    }
    let home = std::env::var("HOME").ok()?;
    let dir = std::env::var("DOCKER_CONFIG").unwrap_or_else(|_| format!("{}/.docker", home));
    let data = std::fs::read(format!("{}/config.json", dir)).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&data).ok()?;
    let auths = v.get("auths")?.as_object()?;
    let keys: Vec<String> = if registry == crate::reference::DEFAULT_REGISTRY {
        vec![
            "https://index.docker.io/v1/".into(),
            "index.docker.io".into(),
            "docker.io".into(),
        ]
    } else {
        vec![registry.into(), format!("https://{}", registry), format!("http://{}", registry)]
    };
    keys.iter()
        .find_map(|k| auths.get(k)?.get("auth")?.as_str().map(|s| s.to_string()))
        .filter(|s| !s.is_empty())
}

fn parse_challenge(header: &str) -> (String, Vec<(String, String)>) {
    let (scheme, rest) = header.split_once(' ').unwrap_or((header, ""));
    let mut params = Vec::new();
    let mut rest = rest.trim();
    while !rest.is_empty() {
        let Some(eq) = rest.find('=') else { break };
        let key = rest[..eq].trim().trim_start_matches(',').trim().to_string();
        rest = &rest[eq + 1..];
        let value;
        if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"').unwrap_or(r.len());
            value = r[..end].to_string();
            rest = r.get(end + 1..).unwrap_or("");
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            value = rest[..end].to_string();
            rest = &rest[end..];
        }
        rest = rest.trim_start_matches(',').trim();
        params.push((key, value));
    }
    (scheme.to_ascii_lowercase(), params)
}

pub fn is_insecure(host: &str) -> bool {
    host.starts_with("localhost")
        || host.starts_with("127.")
        || std::env::var("FAST_DOCKER_INSECURE_REGISTRIES")
            .map(|v| v.split(',').any(|h| h.trim() == host))
            .unwrap_or(false)
}

#[derive(Clone, Copy)]
enum Body<'a> {
    Empty,
    Bytes(&'a [u8]),
    File(&'a std::fs::File, u64),
}

impl Registry {
    pub fn new(r: &Reference) -> Registry {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(30))
            .timeout_read(Duration::from_secs(300))
            .user_agent("fast-docker/0.1")
            .build();
        let host = r.api_host().to_string();
        Registry {
            agent,
            scheme: if is_insecure(&host) { "http" } else { "https" },
            host,
            repository: r.repository.clone(),
            token: None,
            basic: docker_config_auth(&r.registry),
        }
    }

    pub fn token_clone(&self) -> Option<String> {
        self.token.clone()
    }

    pub fn set_basic(&mut self, basic: Option<String>) {
        self.basic = basic;
    }

    pub fn check_login(&mut self, host: &str) -> Result<()> {
        let url = format!("{}://{}/v2/", self.scheme, host);
        match self.agent.get(&url).call() {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(401, r)) => {
                let challenge = r.header("www-authenticate").unwrap_or("").to_string();
                let (scheme, params) = parse_challenge(&challenge);
                if scheme == "basic" {
                    let b = self.basic.clone().unwrap_or_default();
                    return match self.agent.get(&url).set("Authorization", &format!("Basic {}", b)).call() {
                        Ok(_) => Ok(()),
                        Err(e) => Err(anyhow!("{}", e)),
                    };
                }
                let get = |k: &str| params.iter().find(|(pk, _)| pk == k).map(|(_, v)| v.clone());
                let realm = get("realm").ok_or_else(|| anyhow!("auth challenge without realm"))?;
                let mut req = self.agent.get(&realm).set("Authorization", &format!("Basic {}", self.basic.clone().unwrap_or_default()));
                if let Some(s) = get("service") {
                    req = req.query("service", &s);
                }
                req.call().map(|_| ()).map_err(|e| anyhow!("unauthorized: incorrect username or password ({})", e))
            }
            Err(ureq::Error::Transport(t))
                if std::error::Error::source(&t)
                    .and_then(|e| e.downcast_ref::<std::io::Error>())
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused) =>
            {
                Err(anyhow!("Get \"{}\": dial tcp {}: connect: connection refused", url, host))
            }
            Err(e) => Err(anyhow!("{}", e)),
        }
    }

    pub fn set_token(&mut self, token: Option<String>) {
        self.token = token;
    }

    fn url(&self, path: &str) -> String {
        format!("{}://{}/v2/{}/{}", self.scheme, self.host, self.repository, path)
    }

    fn authorize(&mut self, challenge: &str, actions: &str) -> Result<()> {
        let (scheme, params) = parse_challenge(challenge);
        if scheme == "basic" {
            if self.basic.is_none() {
                bail!("unauthorized: authentication required");
            }
            return Ok(());
        }
        let get = |k: &str| params.iter().find(|(pk, _)| pk == k).map(|(_, v)| v.clone());
        let realm = get("realm").ok_or_else(|| anyhow!("auth challenge without realm"))?;
        let mut req = self.agent.get(&realm);
        if let Some(service) = get("service") {
            req = req.query("service", &service);
        }
        let scope = format!("repository:{}:{}", self.repository, actions);
        req = req.query("scope", &scope);
        if let Some(b) = &self.basic {
            req = req.set("Authorization", &format!("Basic {}", b));
        }
        let resp = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                bail!("token request failed: {} {}", code, r.into_string().unwrap_or_default())
            }
            Err(e) => return Err(e).context("token request"),
        };
        let v: serde_json::Value = resp.into_json()?;
        let token = v
            .get("token")
            .or_else(|| v.get("access_token"))
            .and_then(|t| t.as_str())
            .ok_or_else(|| anyhow!("token response without token"))?;
        self.token = Some(token.to_string());
        Ok(())
    }

    fn with_auth(&self, mut req: ureq::Request) -> ureq::Request {
        if let Some(t) = &self.token {
            req = req.set("Authorization", &format!("Bearer {}", t));
        } else if let Some(b) = &self.basic {
            req = req.set("Authorization", &format!("Basic {}", b));
        }
        req
    }

    pub fn send(
        &mut self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        actions: &str,
    ) -> Result<ureq::Response> {
        self.send_body(method, url, headers, body.map_or(Body::Empty, Body::Bytes), actions)
    }

    fn send_body(&mut self, method: &str, url: &str, headers: &[(&str, &str)], body: Body, actions: &str) -> Result<ureq::Response> {
        for attempt in 0..2 {
            let mut req = self.with_auth(self.agent.request(method, url));
            for (k, v) in headers {
                req = req.set(k, v);
            }
            let result = match body {
                Body::Bytes(b) => req.send_bytes(b),
                Body::File(mut file, len) => {
                    file.seek(SeekFrom::Start(0))?;
                    req.set("Content-Length", &len.to_string()).send(file.take(len))
                }
                Body::Empty => req.call(),
            };
            match result {
                Ok(r) => return Ok(r),
                Err(ureq::Error::Status(401, r)) if attempt == 0 => {
                    let challenge = r.header("www-authenticate").unwrap_or("").to_string();
                    self.authorize(&challenge, actions)?;
                }
                Err(ureq::Error::Status(code, r)) => {
                    let body = r.into_string().unwrap_or_default();
                    let msg = serde_json::from_str::<serde_json::Value>(&body)
                        .ok()
                        .and_then(|v| {
                            v.get("errors")?.get(0)?.get("message")?.as_str().map(String::from)
                        })
                        .unwrap_or(body);
                    bail!("{} {}: {}", code, url, msg.trim());
                }
                Err(e) => return Err(e).with_context(|| format!("{} {}", method, url)),
            }
        }
        bail!("unauthorized")
    }

    pub fn list_tags(&mut self) -> Result<Vec<String>> {
        let url = self.url("tags/list");
        let resp = self.send("GET", &url, &[], None, "pull")?;
        let v: serde_json::Value = resp.into_json()?;
        Ok(v["tags"].as_array().into_iter().flatten().filter_map(|t| t.as_str().map(String::from)).collect())
    }

    pub fn get_manifest(&mut self, reference: &str) -> Result<(Vec<u8>, String, String)> {
        let accept = [MT_OCI_INDEX, MT_DOCKER_LIST, MT_OCI_MANIFEST, MT_DOCKER_MANIFEST].join(", ");
        let url = self.url(&format!("manifests/{}", reference));
        let resp = self
            .send("GET", &url, &[("Accept", &accept)], None, "pull")
            .map_err(|e| {
                if e.to_string().starts_with("404") {
                    anyhow!("manifest unknown")
                } else {
                    e
                }
            })?;
        let mt = resp.content_type().to_string();
        let mut body = Vec::new();
        resp.into_reader().take(16 << 20).read_to_end(&mut body)?;
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(&body)));
        if reference.starts_with("sha256:") && reference != digest {
            bail!("manifest digest mismatch: expected {} got {}", reference, digest);
        }
        let mt = if mt.is_empty() || mt == "application/json" || mt == "text/plain" {
            serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("mediaType")?.as_str().map(String::from))
                .unwrap_or_else(|| MT_OCI_MANIFEST.to_string())
        } else {
            mt
        };
        Ok((body, mt, digest))
    }

    pub fn get_blob(&mut self, digest: &str) -> Result<Box<dyn Read + Send>> {
        let url = self.url(&format!("blobs/{}", digest));
        let resp = self.send("GET", &url, &[], None, "pull")?;
        Ok(Box::new(resp.into_reader()))
    }

    pub fn get_blob_bytes(&mut self, digest: &str) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.get_blob(digest)?.read_to_end(&mut out)?;
        let got = format!("sha256:{}", hex::encode(Sha256::digest(&out)));
        if got != digest {
            bail!("blob digest mismatch: expected {} got {}", digest, got);
        }
        Ok(out)
    }

    pub fn blob_exists(&mut self, digest: &str) -> Result<bool> {
        let url = self.url(&format!("blobs/{}", digest));
        match self.send("HEAD", &url, &[], None, "push,pull") {
            Ok(_) => Ok(true),
            Err(e) if e.to_string().starts_with("404") => Ok(false),
            Err(e) if e.to_string().starts_with("401") => bail!("unauthorized: authentication required"),
            Err(e) => Err(e),
        }
    }

    pub fn upload_blob(&mut self, digest: &str, data: &[u8]) -> Result<()> {
        self.upload(digest, Body::Bytes(data))
    }

    pub fn upload_blob_file(&mut self, digest: &str, path: &Path) -> Result<()> {
        let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
        let len = file.metadata()?.len();
        self.upload(digest, Body::File(&file, len))
    }

    fn upload(&mut self, digest: &str, body: Body) -> Result<()> {
        let url = self.url("blobs/uploads/");
        let resp = self.send("POST", &url, &[("Content-Length", "0")], Some(&[]), "push,pull")?;
        let location = resp
            .header("location")
            .ok_or_else(|| anyhow!("upload without location"))?
            .to_string();
        let location = if location.starts_with('/') {
            format!("{}://{}{}", self.scheme, self.host, location)
        } else {
            location
        };
        let sep = if location.contains('?') { '&' } else { '?' };
        let put = format!("{}{}digest={}", location, sep, digest);
        self.send_body("PUT", &put, &[("Content-Type", "application/octet-stream")], body, "push,pull")?;
        Ok(())
    }

    pub fn put_manifest(&mut self, reference: &str, media_type: &str, data: &[u8]) -> Result<()> {
        let url = self.url(&format!("manifests/{}", reference));
        self.send("PUT", &url, &[("Content-Type", media_type)], Some(data), "push,pull")?;
        Ok(())
    }
}

pub fn encode_basic(user: &str, pass: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", user, pass))
}

pub fn search(term: &str, limit: usize) -> Result<Vec<serde_json::Value>> {
    let agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(30)).timeout_read(Duration::from_secs(60)).user_agent("fast-docker/0.1").build();
    let resp: serde_json::Value = agent
        .get("https://index.docker.io/v1/search")
        .query("q", term)
        .query("n", &limit.to_string())
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(c, _) => anyhow!("Unexpected status code {}", c),
            other => anyhow!("{}", other),
        })?
        .into_json()?;
    Ok(resp["results"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .take(limit)
        .map(|r| serde_json::json!({"name": r["name"], "description": r["description"].as_str().unwrap_or_default(), "star_count": r["star_count"].as_u64().unwrap_or(0), "is_official": r["is_official"].as_bool().unwrap_or(false), "is_automated": r["is_automated"].as_bool().unwrap_or(false)}))
        .collect())
}

pub fn search_filtered(term: &str, limit: usize, filters: &crate::filters::Filters) -> Result<Vec<serde_json::Value>> {
    filters.validate(&["is-automated", "is-official", "stars"])?;
    let want = |k: &str| filters.values(k).first().cloned();
    let stars: u64 = want("stars").and_then(|s| s.parse().ok()).unwrap_or(0);
    let official = want("is-official").map(|v| v == "true");
    let automated = want("is-automated").map(|v| v == "true");
    Ok(search(term, limit.max(1))?
        .into_iter()
        .filter(|r| r["star_count"].as_u64().unwrap_or(0) >= stars && official.map(|o| r["is_official"] == o).unwrap_or(true) && automated.map(|a| r["is_automated"] == a).unwrap_or(true))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge() {
        let (s, p) = parse_challenge(
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/alpine:pull""#,
        );
        assert_eq!(s, "bearer");
        assert_eq!(p[0], ("realm".into(), "https://auth.docker.io/token".into()));
        assert_eq!(p[1], ("service".into(), "registry.docker.io".into()));
        assert_eq!(p[2].1, "repository:library/alpine:pull");
    }

    #[test]
    fn file_upload_is_resent_whole_after_an_auth_challenge() {
        use std::io::{BufRead, BufReader, Write};
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let path = std::env::temp_dir().join(format!("fast-docker-upload-{}", crate::util::random_id()));
        std::fs::write(&path, &data).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            while bodies.len() < 2 {
                let (mut s, _) = listener.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let (mut method, mut len, mut auth) = (String::new(), 0usize, false);
                loop {
                    let mut line = String::new();
                    r.read_line(&mut line).unwrap();
                    let line = line.trim_end().to_ascii_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    if method.is_empty() {
                        method = line.split(' ').next().unwrap().to_string();
                    }
                    assert!(!line.starts_with("transfer-encoding"), "{}", line);
                    len = line.strip_prefix("content-length: ").map(|v| v.parse().unwrap()).unwrap_or(len);
                    auth |= line == "authorization: basic dtpw";
                }
                let mut body = vec![0u8; len];
                r.read_exact(&mut body).unwrap();
                let head = match (method.as_str(), bodies.len()) {
                    ("post", _) => "202 Accepted\r\nLocation: /v2/up?s=1",
                    (_, 0) => "401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"r\"",
                    _ => "201 Created",
                };
                if method == "put" {
                    bodies.push((auth, body));
                }
                write!(s, "HTTP/1.1 {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", head).unwrap();
            }
            bodies
        });
        let mut reg = Registry::new(&Reference::parse(&format!("{}/library/probe", host)).unwrap());
        reg.set_basic(Some("dTpw".into()));
        reg.upload_blob_file("sha256:00", &path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let bodies = server.join().unwrap();
        assert!(bodies.iter().all(|(auth, body)| *auth && *body == data), "{:?}", bodies.iter().map(|(a, b)| (a, b.len())).collect::<Vec<_>>());
    }
}

#[cfg(test)]
#[path = "bug_pbt/registry_g6b.rs"]
mod bug_pbt_g6b;

#[cfg(test)]
#[path = "bug_pbt/registry_g9.rs"]
mod bug_pbt_g9;
