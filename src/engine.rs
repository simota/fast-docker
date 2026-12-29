use crate::context::{self, Address, Endpoint, Remote, Tls};
use anyhow::{anyhow, bail, Context as _, Result};
use base64::Engine as _;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore};
use serde_json::{json, Map, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

pub const ENDPOINT_ENV: &str = "FAST_DOCKER_ENDPOINT";
pub const TUNNEL_OPEN: &str = "ok";
pub const LOCAL_SOCKET: &str = "/var/run/fast-docker.sock";
const PINNED_API: (u32, u32) = (1, 47);
const SYSTEM_ROOTS: [&str; 3] = ["/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/cert.pem"];

static ENDPOINT: OnceLock<Endpoint> = OnceLock::new();
static API_PREFIX: OnceLock<String> = OnceLock::new();

pub fn select(args: &[String]) -> Result<std::result::Result<Vec<String>, i32>> {
    let handed = context::process_env(ENDPOINT_ENV);
    std::env::remove_var(ENDPOINT_ENV);
    if let Some(text) = handed {
        set(serde_json::from_str(&text).context("read the engine endpoint")?);
        let rest = args.strip_prefix(&[crate::vmproto::ENDPOINT_COMMAND.to_string()]).unwrap_or(args);
        return Ok(Ok(rest.to_vec()));
    }
    let (selection, rest) = context::take_selection(args)?;
    if let Some(dir) = &selection.config {
        std::env::set_var(context::CONFIG_DIR_ENV, dir);
    }
    let client = context::Client::from_env(PathBuf::from(LOCAL_SOCKET));
    if rest.first().is_some_and(|a| a == "context") {
        return Ok(Err(client.command(&selection, &rest[1..])?));
    }
    set(if context::needs_engine(&rest) { client.resolve(&selection)? } else { Endpoint { context: client.current(&selection)?, remote: None } });
    Ok(Ok(rest))
}

fn set(endpoint: Endpoint) {
    ENDPOINT.set(endpoint).expect("the engine endpoint is chosen once");
}

pub fn remote() -> Option<&'static Remote> {
    ENDPOINT.get().and_then(|e| e.remote.as_ref())
}

pub fn context_name() -> &'static str {
    ENDPOINT.get().map_or(context::DEFAULT, |e| &e.context)
}

#[derive(Debug)]
pub struct ConnectError(pub String);

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConnectError {}

pub fn connect() -> Result<UnixStream> {
    match remote() {
        None => crate::api::connect_in_process(),
        Some(remote) => connect_remote(remote).map_err(|e| ConnectError(format!("{e:#}")).into()),
    }
}

fn connect_remote(remote: &Remote) -> Result<UnixStream> {
    let stream = match &remote.tunnel {
        Some(path) => {
            let mut stream = UnixStream::connect(path).context("reach the host side of the engine connection")?;
            let answer = crate::vmproto::read_line(&mut stream)?;
            if answer != TUNNEL_OPEN {
                bail!("{answer}");
            }
            stream
        }
        None => context::dial(&remote.address).map_err(|e| anyhow!("{}", context::dial_error(&remote.address, &e)))?,
    };
    match (&remote.tls, &remote.address) {
        (Some(tls), Address::Tcp(host)) => secure(stream, tls, host).with_context(|| format!("error during connect: {}", remote.address)),
        _ => Ok(stream),
    }
}

fn certificates(pem: &str, what: &str) -> Result<Vec<CertificateDer<'static>>> {
    let list: Vec<_> = CertificateDer::pem_slice_iter(pem.as_bytes()).collect::<std::result::Result<_, _>>().map_err(|e| anyhow!("{what}: {e}"))?;
    if list.is_empty() {
        bail!("{what}: no certificate found");
    }
    Ok(list)
}

fn tls_config(tls: &Tls) -> Result<ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions()?;
    let builder = if tls.skip_verify {
        builder.dangerous().with_custom_certificate_verifier(Arc::new(crate::swarm_rpc::AcceptAny(provider)))
    } else {
        let text = match &tls.ca {
            Some(ca) => ca.clone(),
            None => SYSTEM_ROOTS.iter().find_map(|p| std::fs::read_to_string(p).ok()).ok_or_else(|| anyhow!("no system CA certificates found; set ca= in the context"))?,
        };
        let mut roots = RootCertStore::empty();
        for cert in certificates(&text, "ca.pem")? {
            roots.add(cert).map_err(|e| anyhow!("ca.pem: {e}"))?;
        }
        builder.with_root_certificates(roots)
    };
    Ok(match (&tls.cert, &tls.key) {
        (Some(cert), Some(key)) => builder.with_client_auth_cert(certificates(cert, "cert.pem")?, PrivateKeyDer::from_pem_slice(key.as_bytes()).map_err(|e| anyhow!("key.pem: {e}"))?)?,
        (None, None) => builder.with_no_client_auth(),
        _ => bail!("cert.pem and key.pem must be given together"),
    })
}

fn secure(mut stream: UnixStream, tls: &Tls, host: &str) -> Result<UnixStream> {
    let name = host.rsplit_once(':').map_or(host, |(name, _)| name).trim_matches(['[', ']']);
    let mut session = ClientConnection::new(Arc::new(tls_config(tls)?), ServerName::try_from(name.to_string())?)?;
    while session.is_handshaking() {
        session.complete_io(&mut stream)?;
    }
    let (ours, theirs) = UnixStream::pair()?;
    std::thread::spawn(move || {
        if let Err(e) = pump(session, stream, &theirs) {
            if !matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::UnexpectedEof) {
                eprintln!("engine connection: {e}");
            }
        }
        let _ = theirs.shutdown(Shutdown::Both);
    });
    Ok(ours)
}

fn pump(mut session: ClientConnection, mut wire: UnixStream, mut app: &UnixStream) -> io::Result<()> {
    wire.set_nonblocking(true)?;
    let mut app_open = true;
    let mut buf = [0u8; 16 * 1024];
    loop {
        loop {
            match session.reader().read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => app.write_all(&buf[..n])?,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        while session.wants_write() {
            match session.write_tls(&mut wire) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        let blocked = session.wants_write();
        let app_fd = if app_open && !blocked { app.as_raw_fd() } else { -1 };
        let mut fds = [
            libc::pollfd { fd: wire.as_raw_fd(), events: libc::POLLIN | if blocked { libc::POLLOUT } else { 0 }, revents: 0 },
            libc::pollfd { fd: app_fd, events: libc::POLLIN, revents: 0 },
        ];
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if fds[0].revents & !libc::POLLOUT != 0 {
            match session.read_tls(&mut wire) {
                Ok(0) => return Ok(()),
                Ok(_) => {
                    session.process_new_packets().map_err(io::Error::other)?;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
        }
        if fds[1].revents != 0 {
            match app.read(&mut buf)? {
                0 => {
                    app_open = false;
                    session.send_close_notify();
                }
                n => session.writer().write_all(&buf[..n])?,
            }
        }
    }
}

#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

pub fn status_of(e: &anyhow::Error) -> Option<u16> {
    e.downcast_ref::<ApiError>().map(|a| a.status)
}

pub fn not_found(e: &anyhow::Error) -> bool {
    status_of(e) == Some(404)
}

pub fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

pub fn query(pairs: &[(&str, &str)]) -> String {
    let set: Vec<String> = pairs.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{k}={}", enc(v))).collect();
    if set.is_empty() { String::new() } else { format!("?{}", set.join("&")) }
}

pub fn filters(args: &[String]) -> Result<String> {
    let map = crate::filters::Filters::from_cli(args)?.to_hash_map();
    Ok(if map.is_empty() { String::new() } else { json!(map).to_string() })
}

fn auth_json(registry: &str) -> Option<Value> {
    let auth = crate::registry::docker_config_auth(registry)?;
    let plain = base64::engine::general_purpose::STANDARD.decode(auth).ok()?;
    let (user, password) = std::str::from_utf8(&plain).ok()?.split_once(':')?;
    let server = if registry == crate::reference::DEFAULT_REGISTRY { "https://index.docker.io/v1/" } else { registry };
    Some(json!({"username": user, "password": password, "serveraddress": server}))
}

pub fn registry_auth(image: &str) -> Result<(&'static str, String)> {
    let registry = crate::reference::Reference::parse(image)?.registry;
    let auth = auth_json(&registry).unwrap_or_else(|| json!({}));
    Ok(("X-Registry-Auth", base64::engine::general_purpose::URL_SAFE.encode(auth.to_string())))
}

pub fn registry_config(registries: &[String]) -> (&'static str, String) {
    let known: Map<String, Value> = registries.iter().filter_map(|r| auth_json(r)).map(|a| (a["serveraddress"].as_str().unwrap_or_default().to_string(), a)).collect();
    ("X-Registry-Config", base64::engine::general_purpose::URL_SAFE.encode(Value::Object(known).to_string()))
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn BufRead + Send>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        header(&self.headers, name)
    }

    pub fn checked(self) -> Result<Response> {
        if self.status >= 400 {
            return Err(Api::decode(self).err().unwrap_or_else(|| anyhow!("the engine refused the request")));
        }
        Ok(self)
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

struct Chunked<R: BufRead> {
    inner: R,
    left: usize,
    done: bool,
}

impl<R: BufRead> Read for Chunked<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        if self.left == 0 {
            let mut line = String::new();
            self.inner.read_line(&mut line)?;
            if line.trim().is_empty() {
                line.clear();
                self.inner.read_line(&mut line)?;
            }
            self.left = usize::from_str_radix(line.trim(), 16).unwrap_or(0);
            if self.left == 0 {
                self.done = true;
                return Ok(0);
            }
        }
        let want = buf.len().min(self.left);
        let n = self.inner.read(&mut buf[..want])?;
        self.left -= n;
        Ok(n)
    }
}

fn read_head(r: &mut impl BufRead) -> Result<(u16, Vec<(String, String)>)> {
    let mut status = String::new();
    if r.read_line(&mut status)? == 0 {
        bail!("the engine closed the connection without answering");
    }
    let code: u16 = status.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or_else(|| anyhow!("bad API response: {:?}", status))?;
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if r.read_line(&mut line)? == 0 || line == "\r\n" {
            return Ok((code, headers));
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.to_string(), v.trim().to_string()));
        }
    }
}

fn read_response(mut r: BufReader<UnixStream>, head: bool) -> Result<Response> {
    let (status, headers) = read_head(&mut r)?;
    let chunked = header(&headers, "transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let length = header(&headers, "content-length").and_then(|v| v.parse::<u64>().ok());
    let body: Box<dyn BufRead + Send> = if head || status == 204 || status == 304 {
        Box::new(io::empty())
    } else if chunked {
        Box::new(BufReader::new(Chunked { inner: r, left: 0, done: false }))
    } else if let Some(n) = length {
        Box::new(BufReader::new(r.take(n)))
    } else {
        Box::new(r)
    };
    Ok(Response { status, headers, body })
}

fn exchange(method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<Response> {
    let mut s = connect()?;
    let mut head = format!("{} {} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n", method, path);
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() || headers.iter().any(|h| h.0 == "Content-Type") {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes())?;
    s.write_all(body)?;
    read_response(BufReader::new(s), method == "HEAD")
}

fn pinned(server: &str) -> String {
    let parsed = server.split_once('.').and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)));
    match parsed {
        Some(v) if v >= PINNED_API => format!("/v{}.{}", PINNED_API.0, PINNED_API.1),
        _ => String::new(),
    }
}

fn versioned(path: &str) -> Result<String> {
    if remote().is_none() {
        return Ok(path.to_string());
    }
    let prefix = match API_PREFIX.get() {
        Some(p) => p,
        None => {
            let ping = exchange("GET", "/_ping", &[], &[])?.checked()?;
            API_PREFIX.get_or_init(|| pinned(ping.header("Api-Version").unwrap_or_default()))
        }
    };
    Ok(format!("{prefix}{path}"))
}

pub struct Api;

impl Api {
    pub fn send(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Response> {
        self.send_with(method, path, &[], body)
    }

    pub fn send_with(&self, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&Value>) -> Result<Response> {
        let payload = body.map(|b| b.to_string()).unwrap_or_default();
        let mut headers = headers.to_vec();
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        exchange(method, &versioned(path)?, &headers, payload.as_bytes())
    }

    pub fn upload(&self, method: &str, path: &str, headers: &[(&str, &str)], write: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<Response> {
        let mut s = connect_versioned()?;
        let mut head = format!("{method} {} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\nContent-Type: application/x-tar\r\nTransfer-Encoding: chunked\r\n", versioned(path)?);
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        s.write_all(format!("{head}\r\n").as_bytes())?;
        let mut out = io::BufWriter::with_capacity(64 * 1024, ChunkWriter(&s));
        let sent = write(&mut out).and_then(|_| Ok(out.flush()?));
        drop(out);
        let refused = |e: &anyhow::Error| e.chain().any(|c| c.downcast_ref::<io::Error>().is_some_and(|e| matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset)));
        match sent {
            Ok(()) => (&s).write_all(b"0\r\n\r\n")?,
            Err(e) if refused(&e) => {}
            Err(e) => return Err(e),
        }
        read_response(BufReader::new(s), false)
    }

    pub fn hijack(&self, path: &str, body: Option<&Value>) -> Result<Hijacked> {
        let mut s = connect_versioned()?;
        let payload = body.map(|b| b.to_string()).unwrap_or_default();
        let head = format!("POST {} HTTP/1.1\r\nHost: docker\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", versioned(path)?, payload.len());
        s.write_all(head.as_bytes())?;
        s.write_all(payload.as_bytes())?;
        let writer = s.try_clone()?;
        let mut reader = BufReader::new(s);
        let peeked = reader.fill_buf()?;
        let status = std::str::from_utf8(&peeked[..peeked.len().min(12)]).ok().and_then(|l| l.split(' ').nth(1)).and_then(|c| c.parse::<u16>().ok());
        if status.is_none_or(|c| c >= 400) {
            Self::decode(read_response(reader, false)?)?;
            bail!("the engine did not open a stream for {path}");
        }
        read_head(&mut reader)?;
        Ok(Hijacked { reader, writer })
    }

    pub fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        Self::decode(self.send(method, path, body)?)
    }

    pub fn put_archive(&self, path: &str, tar: &[u8]) -> Result<Value> {
        Self::decode(exchange("PUT", &versioned(path)?, &[("Content-Type", "application/x-tar")], tar)?)
    }

    pub fn decode(mut resp: Response) -> Result<Value> {
        let mut text = String::new();
        resp.body.read_to_string(&mut text)?;
        let v: Value = if text.trim().is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(Value::String(text.clone())) };
        if resp.status >= 400 {
            let msg = v["message"].as_str().map(String::from).unwrap_or_else(|| text.trim().to_string());
            return Err(ApiError { status: resp.status, message: msg }.into());
        }
        Ok(v)
    }

    pub fn get(&self, path: &str) -> Result<Value> {
        self.call("GET", path, None)
    }

    pub fn post(&self, path: &str, body: Option<&Value>) -> Result<Value> {
        self.call("POST", path, body)
    }

    pub fn delete(&self, path: &str) -> Result<Value> {
        self.call("DELETE", path, None)
    }
}

fn connect_versioned() -> Result<UnixStream> {
    versioned("")?;
    connect()
}

struct ChunkWriter<'a>(&'a UnixStream);

impl Write for ChunkWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if !data.is_empty() {
            self.0.write_all(format!("{:x}\r\n", data.len()).as_bytes())?;
            self.0.write_all(data)?;
            self.0.write_all(b"\r\n")?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

pub struct Hijacked {
    pub reader: BufReader<UnixStream>,
    pub writer: UnixStream,
}

pub fn demux(mut from: impl Read, mut sink: impl FnMut(u8, &[u8]) -> io::Result<()>) -> io::Result<()> {
    let mut header = [0u8; 8];
    loop {
        match from.read_exact(&mut header) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        let mut data = vec![0u8; u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize];
        from.read_exact(&mut data)?;
        sink(header[0], &data)?;
    }
}

pub fn print_stream(from: impl Read, tty: bool) -> io::Result<()> {
    let (mut out, mut err) = (io::stdout(), io::stderr());
    if !tty {
        return demux(from, |stream, data| if stream == 2 { err.write_all(data) } else { out.write_all(data).and_then(|_| out.flush()) });
    }
    let mut from = from;
    let mut buf = [0u8; 8192];
    loop {
        match from.read(&mut buf)? {
            0 => return Ok(()),
            n => out.write_all(&buf[..n]).and_then(|_| out.flush())?,
        }
    }
}

pub fn json_lines(body: impl BufRead, mut each: impl FnMut(&Value) -> Result<()>) -> Result<()> {
    for message in serde_json::Deserializer::from_reader(body).into_iter::<Value>() {
        let v = message?;
        if let Some(e) = v["error"].as_str().or_else(|| v["errorDetail"]["message"].as_str()) {
            bail!("{}", e);
        }
        each(&v)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_use_a_version_the_engine_speaks() {
        assert_eq!(pinned("1.57"), "/v1.47");
        assert_eq!(pinned("1.47"), "/v1.47");
        assert_eq!(pinned("1.43"), "");
        assert_eq!(pinned(""), "");
    }

    #[test]
    fn queries_drop_unset_values() {
        assert_eq!(query(&[("a", "1 2"), ("b", "")]), "?a=1%202");
        assert_eq!(query(&[("b", "")]), "");
        assert_eq!(filters(&[]).unwrap(), "");
        assert_eq!(filters(&["status=exited".into(), "status=dead".into()]).unwrap(), r#"{"status":["exited","dead"]}"#);
    }

    #[test]
    fn demultiplexing_keeps_streams_apart() {
        let wire = [&[1, 0, 0, 0, 0, 0, 0, 2][..], b"hi", &[2, 0, 0, 0, 0, 0, 0, 3], b"err"].concat();
        let mut seen = Vec::new();
        demux(&wire[..], |s, d| {
            seen.push((s, d.to_vec()));
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, [(1, b"hi".to_vec()), (2, b"err".to_vec())]);
        assert!(demux(&wire[..9], |_, _| Ok(())).is_err());
    }

    #[test]
    fn stream_errors_end_the_command() {
        let lines = b"{\"status\":\"a\"}\n{\"errorDetail\":{\"message\":\"boom\"},\"error\":\"boom\"}\n";
        let mut seen = 0;
        let e = json_lines(&lines[..], |_| {
            seen += 1;
            Ok(())
        });
        assert_eq!((seen, e.unwrap_err().to_string()), (1, "boom".to_string()));
    }
}
