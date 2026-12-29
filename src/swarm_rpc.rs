use anyhow::{anyhow, bail, Context, Result};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::hkdf;
use ring::rand::{SecureRandom, SystemRandom};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, ServerConfig, ServerConnection, SignatureScheme, StreamOwned};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

const MAX_FRAME: usize = 64 << 20;

trait Rw: Read + Write + Send {}
impl<T: Read + Write + Send> Rw for T {}

#[derive(Default, Clone, Debug)]
pub struct Peer {
    pub node: Option<String>,
    pub role: Option<String>,
}

pub struct Channel {
    io: Box<dyn Rw>,
    tcp: TcpStream,
}

pub struct Tls {
    pub roots: Vec<Vec<u8>>,
    pub chain: Vec<Vec<u8>>,
    pub key: Option<Vec<u8>>,
    pub server_name: String,
}

struct KeyLen;

impl hkdf::KeyType for KeyLen {
    fn len(&self) -> usize {
        32
    }
}

fn derive(secret: &str, salt: &[u8], label: &[u8]) -> Result<LessSafeKey> {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(secret.as_bytes());
    let info = [label];
    let okm = prk.expand(&info, KeyLen).map_err(|_| anyhow!("key derivation failed"))?;
    let mut key = [0u8; 32];
    okm.fill(&mut key).map_err(|_| anyhow!("key derivation failed"))?;
    Ok(LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &key).map_err(|_| anyhow!("bad key"))?))
}

pub fn seal(secret: &str, data: &[u8]) -> Result<Vec<u8>> {
    let key = derive(secret, b"fast-docker-swarm-autolock", b"kek")?;
    let mut n = [0u8; 12];
    SystemRandom::new().fill(&mut n).map_err(|_| anyhow!("randomness unavailable"))?;
    let mut buf = data.to_vec();
    key.seal_in_place_append_tag(Nonce::assume_unique_for_key(n), Aad::empty(), &mut buf).map_err(|_| anyhow!("encryption failed"))?;
    let mut out = n.to_vec();
    out.extend(buf);
    Ok(out)
}

pub fn open(secret: &str, data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 12 {
        return None;
    }
    let key = derive(secret, b"fast-docker-swarm-autolock", b"kek").ok()?;
    let nonce = Nonce::try_assume_unique_for_key(&data[..12]).ok()?;
    let mut buf = data[12..].to_vec();
    key.open_in_place(nonce, Aad::empty(), &mut buf).ok().map(|p| p.to_vec())
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn root_store(roots: &[Vec<u8>]) -> Result<RootCertStore> {
    let mut store = RootCertStore::empty();
    for r in roots {
        store.add(CertificateDer::from(r.clone())).map_err(|e| anyhow!("invalid swarm root CA: {}", e))?;
    }
    Ok(store)
}

fn chain(t: &Tls) -> Vec<CertificateDer<'static>> {
    t.chain.iter().map(|c| CertificateDer::from(c.clone())).collect()
}

pub fn server_config(t: &Tls) -> Result<Arc<ServerConfig>> {
    let key = t.key.clone().ok_or_else(|| anyhow!("node key unavailable"))?;
    let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(root_store(&t.roots)?), provider()).allow_unauthenticated().build()?;
    let cfg = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain(t), PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)))?;
    Ok(Arc::new(cfg))
}

#[derive(Debug)]
pub struct AcceptAny(pub Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAny {
    fn verify_server_cert(&self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn client_config(t: Option<&Tls>) -> Result<Arc<ClientConfig>> {
    let builder = ClientConfig::builder_with_provider(provider()).with_safe_default_protocol_versions()?;
    let cfg = match t {
        None => builder.dangerous().with_custom_certificate_verifier(Arc::new(AcceptAny(provider()))).with_no_client_auth(),
        Some(t) => {
            let b = builder.with_root_certificates(root_store(&t.roots)?);
            match &t.key {
                Some(k) if !t.chain.is_empty() => b.with_client_auth_cert(chain(t), PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(k.clone())))?,
                _ => b.with_no_client_auth(),
            }
        }
    };
    Ok(Arc::new(cfg))
}

pub fn https_insecure_config() -> Result<Arc<ClientConfig>> {
    client_config(None)
}

pub fn https_config(roots: Vec<Vec<u8>>) -> Result<Arc<ClientConfig>> {
    client_config(Some(&Tls { roots, chain: vec![], key: None, server_name: String::new() }))
}

fn read_frame(s: &mut dyn Read) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_FRAME {
        bail!("swarm: frame of {} bytes exceeds limit", n);
    }
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf)?;
    Ok(buf)
}

impl Channel {
    pub fn send(&mut self, v: &Value) -> Result<()> {
        let data = serde_json::to_vec(v)?;
        let mut frame = (data.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(&data);
        self.io.write_all(&frame)?;
        self.io.flush()?;
        Ok(())
    }

    pub fn recv(&mut self) -> Result<Value> {
        let data = read_frame(&mut self.io)?;
        Ok(serde_json::from_slice(&data)?)
    }

    pub fn set_timeout(&self, d: Option<Duration>) {
        let _ = self.tcp.set_read_timeout(d);
    }

    pub fn local_ip(&self) -> Option<String> {
        self.tcp.local_addr().ok().map(|a| a.ip().to_string())
    }

    pub fn peer_ip(&self) -> Option<String> {
        self.tcp.peer_addr().ok().map(|a| a.ip().to_string())
    }
}

pub fn connect(addr: &str, tls: Option<&Tls>) -> Result<Channel> {
    let target = if addr.contains(':') { addr.to_string() } else { format!("{}:2377", addr) };
    let sa = target.to_socket_addrs()?.next().ok_or_else(|| anyhow!("cannot resolve {}", target))?;
    let stream = TcpStream::connect_timeout(&sa, Duration::from_secs(5)).with_context(|| format!("connect to swarm node {}", target))?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let name = ServerName::try_from(tls.map(|t| t.server_name.clone()).unwrap_or_else(|| "swarm-manager".into())).map_err(|_| anyhow!("invalid server name"))?;
    let mut conn = ClientConnection::new(client_config(tls)?, name)?;
    let mut tcp = stream.try_clone()?;
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp).with_context(|| format!("TLS handshake with swarm node {}", target))?;
    }
    Ok(Channel { io: Box::new(StreamOwned::new(conn, tcp)), tcp: stream })
}

pub fn call(addr: &str, tls: Option<&Tls>, method: &str, body: Value) -> Result<Value> {
    let mut ch = connect(addr, tls)?;
    ch.send(&json!({"method": method, "body": body}))?;
    let resp = ch.recv()?;
    match resp["error"].as_str() {
        Some(e) => Err(anyhow::Error::new(crate::swarm::SwarmError(resp["code"].as_u64().unwrap_or(500) as u16, e.to_string()))),
        None => Ok(resp["result"].clone()),
    }
}

pub type Handler = Arc<dyn Fn(&Peer, &str, Value, &mut Channel) -> Result<Option<Value>> + Send + Sync>;
pub type ServerTls = Arc<dyn Fn() -> Option<Arc<ServerConfig>> + Send + Sync>;

pub fn serve(listener: TcpListener, tls: ServerTls, handler: Handler) {
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        let (tls, handler) = (tls.clone(), handler.clone());
        std::thread::spawn(move || {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
            let _ = stream.set_nodelay(true);
            let Some(cfg) = tls() else { return };
            let Ok(mut server) = ServerConnection::new(cfg) else { return };
            let Ok(mut tcp) = stream.try_clone() else { return };
            while server.is_handshaking() {
                if server.complete_io(&mut tcp).is_err() {
                    return;
                }
            }
            let peer = server.peer_certificates().and_then(|c| c.first()).and_then(|leaf| crate::swarm_ca::subject_of(leaf.as_ref())).map(|(cn, role)| Peer { node: Some(cn), role: Some(role) }).unwrap_or_default();
            let mut ch = Channel { io: Box::new(StreamOwned::new(server, tcp)), tcp: stream };
            let Ok(req) = ch.recv() else { return };
            let method = req["method"].as_str().unwrap_or_default().to_string();
            let resp = match handler(&peer, &method, req["body"].clone(), &mut ch) {
                Ok(Some(v)) => json!({"result": v}),
                Ok(None) => return,
                Err(e) => {
                    let code = e.downcast_ref::<crate::swarm::SwarmError>().map(|s| s.0).unwrap_or(500);
                    json!({"error": crate::runtime::error_message(&e), "code": code})
                }
            };
            let _ = ch.send(&resp);
        });
    }
}
