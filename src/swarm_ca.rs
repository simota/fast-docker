use crate::util;
use anyhow::{anyhow, Result};
use base64::Engine;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{EcdsaKeyPair, KeyPair, RsaKeyPair, ECDSA_P256_SHA256_ASN1_SIGNING, RSA_PKCS1_SHA256};
use sha2::{Digest, Sha256};

const OID_EC_PUBLIC_KEY: &[u64] = &[1, 2, 840, 10045, 2, 1];
const OID_P256: &[u64] = &[1, 2, 840, 10045, 3, 1, 7];
const OID_ECDSA_SHA256: &[u64] = &[1, 2, 840, 10045, 4, 3, 2];
const OID_RSA_SHA256: &[u64] = &[1, 2, 840, 113549, 1, 1, 11];
const OID_CN: &[u64] = &[2, 5, 4, 3];
const OID_O: &[u64] = &[2, 5, 4, 10];
const OID_OU: &[u64] = &[2, 5, 4, 11];
const OID_BASIC_CONSTRAINTS: &[u64] = &[2, 5, 29, 19];
const OID_KEY_USAGE: &[u64] = &[2, 5, 29, 15];
const OID_EXT_KEY_USAGE: &[u64] = &[2, 5, 29, 37];
const OID_SAN: &[u64] = &[2, 5, 29, 17];
const OID_SERVER_AUTH: &[u64] = &[1, 3, 6, 1, 5, 5, 7, 3, 1];
const OID_CLIENT_AUTH: &[u64] = &[1, 3, 6, 1, 5, 5, 7, 3, 2];
const NS: i128 = 1_000_000_000;
const CA_VALIDITY_SECS: i128 = 20 * 365 * 24 * 3600;

fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let n = body.len();
    if n < 128 {
        out.push(n as u8);
    } else {
        let bytes: Vec<u8> = n.to_be_bytes().iter().copied().skip_while(|b| *b == 0).collect();
        out.push(0x80 | bytes.len() as u8);
        out.extend_from_slice(&bytes);
    }
    out.extend_from_slice(body);
    out
}

fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
    tlv(0x30, &parts.concat())
}

fn oid(arcs: &[u64]) -> Vec<u8> {
    let mut body = vec![(arcs[0] * 40 + arcs[1]) as u8];
    for &a in &arcs[2..] {
        let mut chunk = vec![(a & 0x7f) as u8];
        let mut v = a >> 7;
        while v > 0 {
            chunk.push(((v & 0x7f) as u8) | 0x80);
            v >>= 7;
        }
        chunk.reverse();
        body.extend(chunk);
    }
    tlv(0x06, &body)
}

fn uint(bytes: &[u8]) -> Vec<u8> {
    let mut b: Vec<u8> = bytes.iter().copied().skip_while(|x| *x == 0).collect();
    if b.is_empty() || b[0] & 0x80 != 0 {
        b.insert(0, 0);
    }
    tlv(0x02, &b)
}

fn bit_string(unused: u8, bytes: &[u8]) -> Vec<u8> {
    let mut b = vec![unused];
    b.extend_from_slice(bytes);
    tlv(0x03, &b)
}

fn time(nanos: i128) -> Vec<u8> {
    let s = util::rfc3339(nanos);
    let digits: String = s[..19].chars().filter(|c| c.is_ascii_digit()).collect();
    let year: i32 = digits[..4].parse().unwrap_or(1970);
    if (1950..2050).contains(&year) {
        tlv(0x17, format!("{}Z", &digits[2..]).as_bytes())
    } else {
        tlv(0x18, format!("{}Z", digits).as_bytes())
    }
}

fn name(attrs: &[(&[u64], &str)]) -> Vec<u8> {
    let printable = |v: &str| v.chars().all(|c| c.is_ascii_alphanumeric() || " '()+,-./:=?".contains(c));
    seq(&attrs.iter().map(|(o, v)| tlv(0x31, &seq(&[oid(o), tlv(if printable(v) { 0x13 } else { 0x0c }, v.as_bytes())]))).collect::<Vec<_>>())
}

fn extension(id: &[u64], critical: bool, value: Vec<u8>) -> Vec<u8> {
    let mut parts = vec![oid(id)];
    if critical {
        parts.push(tlv(0x01, &[0xff]));
    }
    parts.push(tlv(0x04, &value));
    seq(&parts)
}

fn spki(point: &[u8]) -> Vec<u8> {
    seq(&[seq(&[oid(OID_EC_PUBLIC_KEY), oid(OID_P256)]), bit_string(0, point)])
}

pub fn pem(label: &str, der: &[u8]) -> String {
    let b = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = format!("-----BEGIN {}-----\n", label);
    for chunk in b.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push('\n');
    }
    out.push_str(&format!("-----END {}-----\n", label));
    out
}

pub fn pem_ders(text: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut body = String::new();
    let mut inside = false;
    for l in text.lines() {
        if l.starts_with("-----BEGIN") {
            inside = true;
            body.clear();
        } else if l.starts_with("-----END") {
            inside = false;
            if let Ok(d) = base64::engine::general_purpose::STANDARD.decode(body.trim()) {
                out.push(d);
            }
        } else if inside && !l.contains(':') {
            body.push_str(l.trim());
        }
    }
    out
}

pub fn pem_der(text: &str) -> Option<Vec<u8>> {
    pem_ders(text).into_iter().next()
}

pub fn first_pem(text: &str) -> String {
    pem_der(text).map(|d| pem("CERTIFICATE", &d)).unwrap_or_default()
}

pub struct KeyMaterial {
    pub pkcs8: Vec<u8>,
    pub public: Vec<u8>,
}

pub fn generate_key() -> Result<KeyMaterial> {
    let rng = SystemRandom::new();
    let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).map_err(|_| anyhow!("key generation failed"))?;
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, doc.as_ref(), &rng).map_err(|_| anyhow!("invalid generated key"))?;
    Ok(KeyMaterial { pkcs8: doc.as_ref().to_vec(), public: kp.public_key().as_ref().to_vec() })
}

pub fn public_spki(pkcs8: &[u8]) -> Result<Vec<u8>> {
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8, &SystemRandom::new()).map_err(|_| anyhow!("invalid key"))?;
    Ok(spki(kp.public_key().as_ref()))
}

pub enum Signer {
    Ec(EcdsaKeyPair),
    Rsa(RsaKeyPair),
}

impl Signer {
    pub fn parse(key_pem: &str) -> Result<Signer> {
        let der = pem_der(key_pem).ok_or_else(|| anyhow!("invalid CA key PEM"))?;
        let rng = SystemRandom::new();
        if key_pem.contains("BEGIN EC PRIVATE KEY") {
            let pkcs8 = seq(&[uint(&[0]), seq(&[oid(OID_EC_PUBLIC_KEY), oid(OID_P256)]), tlv(0x04, &der)]);
            return EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &pkcs8, &rng).map(Signer::Ec).map_err(|_| anyhow!("unsupported EC CA key: only P-256 keys are supported"));
        }
        if key_pem.contains("BEGIN RSA PRIVATE KEY") {
            return RsaKeyPair::from_der(&der).map(Signer::Rsa).map_err(|_| anyhow!("invalid RSA CA key"));
        }
        if let Ok(k) = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &der, &rng) {
            return Ok(Signer::Ec(k));
        }
        RsaKeyPair::from_pkcs8(&der).map(Signer::Rsa).map_err(|_| anyhow!("unsupported CA key: expected an ECDSA P-256 or RSA private key"))
    }

    fn alg(&self) -> Vec<u8> {
        match self {
            Signer::Ec(_) => seq(&[oid(OID_ECDSA_SHA256)]),
            Signer::Rsa(_) => seq(&[oid(OID_RSA_SHA256), tlv(0x05, &[])]),
        }
    }

    fn spki_point(&self) -> Vec<u8> {
        match self {
            Signer::Ec(k) => k.public_key().as_ref().to_vec(),
            Signer::Rsa(k) => k.public().as_ref().to_vec(),
        }
    }

    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>> {
        let rng = SystemRandom::new();
        match self {
            Signer::Ec(k) => Ok(k.sign(&rng, msg).map_err(|_| anyhow!("signing failed"))?.as_ref().to_vec()),
            Signer::Rsa(k) => {
                let mut sig = vec![0u8; k.public().modulus_len()];
                k.sign(&RSA_PKCS1_SHA256, &rng, msg, &mut sig).map_err(|_| anyhow!("signing failed"))?;
                Ok(sig)
            }
        }
    }
}

fn sign_cert(tbs: Vec<u8>, signer: &Signer) -> Result<Vec<u8>> {
    let sig = signer.sign(&tbs)?;
    Ok(seq(&[tbs, signer.alg(), bit_string(0, &sig)]))
}

pub fn check_ca_pair(cert_pem: &str, key_pem: &str) -> Result<()> {
    let signer = Signer::parse(key_pem)?;
    let fields = pem_der(cert_pem).and_then(|d| tbs_fields(&d)).ok_or_else(|| anyhow!("invalid CA certificate"))?;
    let spki_field = fields.get(6).ok_or_else(|| anyhow!("invalid CA certificate"))?;
    let point = signer.spki_point();
    if !spki_field.windows(point.len()).any(|w| w == point.as_slice()) {
        anyhow::bail!("the signing CA key does not match the signing CA certificate");
    }
    Ok(())
}

fn serial() -> Vec<u8> {
    let mut b = [0u8; 16];
    let _ = SystemRandom::new().fill(&mut b);
    b[0] &= 0x7f;
    b[0] |= 0x01;
    uint(&b)
}

fn ca_name() -> Vec<u8> {
    name(&[(OID_CN, "swarm-ca")])
}

pub struct Ca {
    pub cert_pem: String,
    pub key_pem: String,
}

pub fn new_root() -> Result<Ca> {
    let key = generate_key()?;
    let now = util::now_nanos();
    let tbs = seq(&[
        tlv(0xa0, &uint(&[2])),
        serial(),
        seq(&[oid(OID_ECDSA_SHA256)]),
        ca_name(),
        seq(&[time(now - 3600 * NS), time(now + CA_VALIDITY_SECS * NS)]),
        ca_name(),
        spki(&key.public),
        tlv(0xa3, &seq(&[extension(OID_KEY_USAGE, true, bit_string(1, &[0x86])), extension(OID_BASIC_CONSTRAINTS, true, seq(&[tlv(0x01, &[0xff])]))])),
    ]);
    let key_pem = pem("PRIVATE KEY", &key.pkcs8);
    let der = sign_cert(tbs, &Signer::parse(&key_pem)?)?;
    Ok(Ca { cert_pem: pem("CERTIFICATE", &der), key_pem })
}

pub fn issue(ca_cert: &str, ca_key: &str, public_spki: &[u8], node_id: &str, role: &str, cluster_id: &str, expiry_nanos: i128) -> Result<String> {
    let signer = Signer::parse(ca_key)?;
    let issuer = pem_der(ca_cert).and_then(|d| tbs_fields(&d)).and_then(|f| f.get(5).cloned()).ok_or_else(|| anyhow!("invalid CA certificate"))?;
    let ou = format!("swarm-{}", role);
    let now = util::now_nanos();
    let san = seq(&[tlv(0x82, ou.as_bytes()), tlv(0x82, node_id.as_bytes())]);
    let tbs = seq(&[
        tlv(0xa0, &uint(&[2])),
        serial(),
        signer.alg(),
        issuer,
        seq(&[time(now - 3600 * NS), time(now + expiry_nanos)]),
        name(&[(OID_O, cluster_id), (OID_OU, &ou), (OID_CN, node_id)]),
        public_spki.to_vec(),
        tlv(
            0xa3,
            &seq(&[
                extension(OID_KEY_USAGE, true, bit_string(5, &[0xa0])),
                extension(OID_EXT_KEY_USAGE, false, seq(&[oid(OID_SERVER_AUTH), oid(OID_CLIENT_AUTH)])),
                extension(OID_BASIC_CONSTRAINTS, true, seq(&[])),
                extension(OID_SAN, false, san),
            ]),
        ),
    ]);
    Ok(pem("CERTIFICATE", &sign_cert(tbs, &signer)?))
}

fn base36(bytes: &[u8], width: usize) -> String {
    const ALPHA: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut n = bytes.to_vec();
    let mut out = Vec::new();
    while n.iter().any(|b| *b != 0) {
        let mut rem = 0u32;
        for b in n.iter_mut() {
            let cur = (rem << 8) | *b as u32;
            *b = (cur / 36) as u8;
            rem = cur % 36;
        }
        out.push(ALPHA[rem as usize]);
    }
    while out.len() < width {
        out.push(b'0');
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

fn from_base36(s: &str, len: usize) -> Option<Vec<u8>> {
    let mut n = vec![0u8; len];
    for c in s.chars() {
        let d = c.to_digit(36)?;
        let mut carry = d;
        for b in n.iter_mut().rev() {
            let cur = (*b as u32) * 36 + carry;
            *b = (cur & 0xff) as u8;
            carry = cur >> 8;
        }
        if carry != 0 {
            return None;
        }
    }
    Some(n)
}

pub fn digest(cert_pem: &str) -> Vec<u8> {
    Sha256::digest(pem_der(cert_pem).unwrap_or_default()).to_vec()
}

pub fn join_token(cert_pem: &str, secret: &str) -> String {
    format!("SWMTKN-1-{}-{}", base36(&digest(cert_pem), 50), secret)
}

pub fn token_secret() -> String {
    let mut b = [0u8; 16];
    let _ = SystemRandom::new().fill(&mut b);
    base36(&b, 25)
}

pub fn token_parts(token: &str) -> Option<(String, String)> {
    let rest = token.strip_prefix("SWMTKN-1-")?;
    let (d, s) = rest.rsplit_once('-')?;
    (d.len() == 50 && !s.is_empty()).then(|| (d.to_string(), s.to_string()))
}

pub fn token_digest_hex(token: &str) -> Option<String> {
    let (d, _) = token_parts(token)?;
    from_base36(&d, 32).map(hex::encode)
}

fn read_tlv(der: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *der.first()?;
    let first = *der.get(1)? as usize;
    let (len, hdr) = if first < 0x80 {
        (first, 2)
    } else {
        let n = first & 0x7f;
        let mut l = 0usize;
        for i in 0..n {
            l = (l << 8) | *der.get(2 + i)? as usize;
        }
        (l, 2 + n)
    };
    let body = der.get(hdr..hdr + len)?;
    Some((tag, body, der.get(hdr + len..)?))
}

fn tbs_fields(cert_der: &[u8]) -> Option<Vec<Vec<u8>>> {
    let (_, cert, _) = read_tlv(cert_der)?;
    let (_, tbs, _) = read_tlv(cert)?;
    let mut fields = Vec::new();
    let mut rest = tbs;
    while !rest.is_empty() {
        let start = rest;
        let (_, _, next) = read_tlv(rest)?;
        fields.push(start[..start.len() - next.len()].to_vec());
        rest = next;
    }
    Some(fields)
}

pub struct TlsInfo {
    pub trust_root: String,
    pub issuer_subject: String,
    pub issuer_public_key: String,
}

pub fn tls_info(ca_pem: &str) -> Option<TlsInfo> {
    let der = pem_der(ca_pem)?;
    let f = tbs_fields(&der)?;
    let b64 = base64::engine::general_purpose::STANDARD;
    Some(TlsInfo { trust_root: ca_pem.to_string(), issuer_subject: b64.encode(f.get(5)?), issuer_public_key: b64.encode(f.get(6)?) })
}

fn attr(subject: &[u8], id: &[u64]) -> Option<String> {
    let o = oid(id);
    let pos = subject.windows(o.len()).position(|w| w == o.as_slice())?;
    let (_, value, _) = read_tlv(&subject[pos + o.len()..])?;
    std::str::from_utf8(value).ok().map(String::from)
}

pub fn subject_of(cert_der: &[u8]) -> Option<(String, String)> {
    let subject = tbs_fields(cert_der)?.get(5)?.clone();
    Some((attr(&subject, OID_CN)?, attr(&subject, OID_OU)?.strip_prefix("swarm-")?.to_string()))
}

pub fn cert_role(cert_pem: &str) -> Option<String> {
    subject_of(&pem_der(cert_pem)?).map(|(_, r)| r)
}

pub fn csr(pkcs8: &[u8]) -> Result<String> {
    csr_named(pkcs8, seq(&[]))
}

pub fn csr_with_subject(pkcs8: &[u8], cn: &str) -> Result<String> {
    csr_named(pkcs8, name(&[(OID_CN, cn)]))
}

fn csr_named(pkcs8: &[u8], subject: Vec<u8>) -> Result<String> {
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8, &SystemRandom::new()).map_err(|_| anyhow!("only ECDSA P-256 keys can be used for certificate requests"))?;
    let info = seq(&[uint(&[0]), subject, spki(kp.public_key().as_ref()), tlv(0xa0, &[])]);
    let signer = Signer::Ec(kp);
    Ok(pem("CERTIFICATE REQUEST", &sign_cert(info, &signer)?))
}

pub fn cross_sign(new_root: &str, old_root: &str, old_key: &str) -> Result<String> {
    let signer = Signer::parse(old_key)?;
    let nf = pem_der(new_root).and_then(|d| tbs_fields(&d)).ok_or_else(|| anyhow!("invalid CA certificate"))?;
    let of = pem_der(old_root).and_then(|d| tbs_fields(&d)).ok_or_else(|| anyhow!("invalid CA certificate"))?;
    let now = util::now_nanos();
    let tbs = seq(&[
        tlv(0xa0, &uint(&[2])),
        serial(),
        signer.alg(),
        of[5].clone(),
        seq(&[time(now - 3600 * NS), time(now + CA_VALIDITY_SECS * NS)]),
        nf[5].clone(),
        nf[6].clone(),
        tlv(0xa3, &seq(&[extension(OID_KEY_USAGE, true, bit_string(1, &[0x86])), extension(OID_BASIC_CONSTRAINTS, true, seq(&[tlv(0x01, &[0xff])]))])),
    ]);
    Ok(pem("CERTIFICATE", &sign_cert(tbs, &signer)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_digest_roundtrip() {
        let ca = new_root().unwrap();
        let t = join_token(&ca.cert_pem, &token_secret());
        assert_eq!(token_digest_hex(&t).unwrap(), hex::encode(digest(&ca.cert_pem)));
        assert_eq!(token_parts(&t).unwrap().0.len(), 50);
    }

    #[test]
    fn issued_cert_carries_role() {
        let ca = new_root().unwrap();
        let node = generate_key().unwrap();
        let cert = issue(&ca.cert_pem, &ca.key_pem, &public_spki(&node.pkcs8).unwrap(), "abc", "worker", "cluster", 90 * 24 * 3600 * NS).unwrap();
        assert_eq!(cert_role(&cert).as_deref(), Some("worker"));
        let info = tls_info(&ca.cert_pem).unwrap();
        assert!(!info.issuer_subject.is_empty() && !info.issuer_public_key.is_empty());
    }
}
