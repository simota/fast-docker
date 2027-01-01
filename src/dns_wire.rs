use std::net::{IpAddr, Ipv4Addr};

const TTL: u32 = 600;
const HEADER: usize = 12;
/// Limits of a label and of an encoded name: RFC 1035, section 3.1.
const MAX_LABEL: usize = 63;
const MAX_NAME: usize = 255;

pub struct Question {
    pub name: String,
    pub qtype: u16,
    end: usize,
}

/// Where the name of the only question ends, if it, its type and its class are whole.
fn name_end(msg: &[u8]) -> Option<usize> {
    if msg.len() < HEADER || u16::from_be_bytes([msg[4], msg[5]]) != 1 {
        return None;
    }
    let mut i = HEADER;
    loop {
        let len = *msg.get(i)? as usize;
        i += 1 + len;
        if len > MAX_LABEL || i - HEADER > MAX_NAME {
            return None;
        }
        if len == 0 {
            return (i + 4 <= msg.len()).then_some(i);
        }
    }
}

pub fn parse_question(msg: &[u8]) -> Option<Question> {
    let name_end = name_end(msg)?;
    let mut labels = Vec::new();
    let mut rest = &msg[HEADER..name_end - 1];
    while let Some((len, tail)) = rest.split_first() {
        let (label, tail) = tail.split_at(*len as usize);
        labels.push(String::from_utf8_lossy(label).to_ascii_lowercase());
        rest = tail;
    }
    let qtype = u16::from_be_bytes([msg[name_end], msg[name_end + 1]]);
    Some(Question { name: labels.join("."), qtype, end: name_end + 4 })
}

pub fn reply(query: &[u8], q: &Question, rcode: u8, answers: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(q.end + answers.len() * 32);
    out.extend_from_slice(&query[0..2]);
    let rd = query[2] & 0x01;
    out.push(0x80 | (query[2] & 0x78) | 0x04 | rd);
    out.push(0x80 | rcode);
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&(answers.len() as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&query[HEADER..q.end]);
    for (ty, rdata) in answers {
        out.extend_from_slice(&[0xc0, 0x0c]);
        out.extend_from_slice(&ty.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&TTL.to_be_bytes());
        out.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        out.extend_from_slice(rdata);
    }
    out
}

pub fn encode_name(name: &str) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    for l in name.split('.').filter(|l| !l.is_empty()) {
        v.push(u8::try_from(l.len()).ok().filter(|n| *n as usize <= MAX_LABEL)?);
        v.extend_from_slice(l.as_bytes());
    }
    v.push(0);
    (v.len() <= MAX_NAME).then_some(v)
}

pub fn ptr_target(name: &str) -> Option<IpAddr> {
    let octet = |x: &str| x.parse::<u8>().ok().filter(|_| !x.starts_with('+'));
    let octets: Vec<u8> = name.strip_suffix(".in-addr.arpa")?.split('.').map(octet).collect::<Option<_>>()?;
    let [d, c, b, a] = octets[..] else { return None };
    Some(Ipv4Addr::new(a, b, c, d).into())
}

#[cfg(test)]
#[path = "bug_pbt/dns_wire.rs"]
mod bug_pbt;
