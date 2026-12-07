use crate::hpack_tables::{HUFFMAN, STATIC};
use anyhow::{anyhow, bail, Result};
use std::collections::VecDeque;
use std::sync::OnceLock;

pub type Header = (String, String);

pub struct Decoder {
    table: VecDeque<Header>,
    size: usize,
    max: usize,
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder { table: VecDeque::new(), size: 0, max: 4096 }
    }
}

fn int(buf: &[u8], pos: &mut usize, prefix: u8) -> Result<usize> {
    let mask = ((1u16 << prefix) - 1) as u8;
    let first = *buf.get(*pos).ok_or_else(|| anyhow!("hpack: truncated integer"))? & mask;
    *pos += 1;
    if first < mask {
        return Ok(first as usize);
    }
    let mut v = mask as usize;
    let mut shift = 0;
    loop {
        let b = *buf.get(*pos).ok_or_else(|| anyhow!("hpack: truncated integer"))?;
        *pos += 1;
        if shift > 28 {
            bail!("hpack: integer overflow");
        }
        v += ((b & 0x7f) as usize) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            return Ok(v);
        }
    }
}

fn put_int(out: &mut Vec<u8>, flags: u8, prefix: u8, v: usize) {
    let mask = ((1u16 << prefix) - 1) as usize;
    if v < mask {
        out.push(flags | v as u8);
        return;
    }
    out.push(flags | mask as u8);
    let mut v = v - mask;
    while v >= 128 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

struct Node {
    children: [i32; 2],
    sym: i32,
}

fn huffman_tree() -> &'static Vec<Node> {
    static TREE: OnceLock<Vec<Node>> = OnceLock::new();
    TREE.get_or_init(|| {
        let mut t = vec![Node { children: [-1, -1], sym: -1 }];
        for (sym, &(code, len)) in HUFFMAN.iter().enumerate() {
            let mut n = 0usize;
            for i in (0..len).rev() {
                let bit = ((code >> i) & 1) as usize;
                if t[n].children[bit] < 0 {
                    t.push(Node { children: [-1, -1], sym: -1 });
                    let idx = (t.len() - 1) as i32;
                    t[n].children[bit] = idx;
                }
                n = t[n].children[bit] as usize;
            }
            t[n].sym = sym as i32;
        }
        t
    })
}

fn huffman_decode(data: &[u8]) -> Result<Vec<u8>> {
    let t = huffman_tree();
    let mut out = Vec::with_capacity(data.len() * 8 / 5);
    let mut n = 0usize;
    let mut depth = 0;
    let mut all_ones = true;
    for &b in data {
        for i in (0..8).rev() {
            let bit = ((b >> i) & 1) as usize;
            all_ones &= bit == 1;
            let next = t[n].children[bit];
            if next < 0 {
                bail!("hpack: invalid huffman code");
            }
            n = next as usize;
            depth += 1;
            if t[n].sym >= 0 {
                if t[n].sym == 256 {
                    bail!("hpack: EOS in huffman string");
                }
                out.push(t[n].sym as u8);
                n = 0;
                depth = 0;
                all_ones = true;
            }
        }
    }
    if depth > 7 || !all_ones {
        bail!("hpack: invalid huffman padding");
    }
    Ok(out)
}

fn string(buf: &[u8], pos: &mut usize) -> Result<String> {
    let huff = buf.get(*pos).map(|b| b & 0x80 != 0).ok_or_else(|| anyhow!("hpack: truncated string"))?;
    let len = int(buf, pos, 7)?;
    let end = pos.checked_add(len).filter(|e| *e <= buf.len()).ok_or_else(|| anyhow!("hpack: truncated string"))?;
    let raw = &buf[*pos..end];
    *pos = end;
    let bytes = if huff { huffman_decode(raw)? } else { raw.to_vec() };
    String::from_utf8(bytes).map_err(|_| anyhow!("hpack: header is not utf-8"))
}

impl Decoder {
    fn entry(&self, idx: usize) -> Result<Header> {
        if idx == 0 {
            bail!("hpack: index 0");
        }
        if idx <= STATIC.len() {
            let (n, v) = STATIC[idx - 1];
            return Ok((n.to_string(), v.to_string()));
        }
        self.table.get(idx - STATIC.len() - 1).cloned().ok_or_else(|| anyhow!("hpack: index {} out of range", idx))
    }

    fn evict(&mut self) {
        while self.size > self.max {
            match self.table.pop_back() {
                Some((n, v)) => self.size -= n.len() + v.len() + 32,
                None => break,
            }
        }
    }

    fn insert(&mut self, h: Header) {
        self.size += h.0.len() + h.1.len() + 32;
        self.table.push_front(h);
        self.evict();
    }

    pub fn decode(&mut self, buf: &[u8]) -> Result<Vec<Header>> {
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < buf.len() {
            let b = buf[pos];
            if b & 0x80 != 0 {
                let idx = int(buf, &mut pos, 7)?;
                out.push(self.entry(idx)?);
            } else if b & 0x40 != 0 {
                let idx = int(buf, &mut pos, 6)?;
                let name = if idx == 0 { string(buf, &mut pos)? } else { self.entry(idx)?.0 };
                let value = string(buf, &mut pos)?;
                self.insert((name.clone(), value.clone()));
                out.push((name, value));
            } else if b & 0x20 != 0 {
                let max = int(buf, &mut pos, 5)?;
                if max > 4096 {
                    bail!("hpack: table size update {} above limit", max);
                }
                self.max = max;
                self.evict();
            } else {
                let idx = int(buf, &mut pos, 4)?;
                let name = if idx == 0 { string(buf, &mut pos)? } else { self.entry(idx)?.0 };
                let value = string(buf, &mut pos)?;
                out.push((name, value));
            }
        }
        Ok(out)
    }
}

pub fn encode(headers: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, value) in headers {
        if let Some(i) = STATIC.iter().position(|(n, v)| n == name && v == value) {
            put_int(&mut out, 0x80, 7, i + 1);
            continue;
        }
        match STATIC.iter().position(|(n, _)| n == name) {
            Some(i) => put_int(&mut out, 0x00, 4, i + 1),
            None => {
                out.push(0);
                put_int(&mut out, 0, 7, name.len());
                out.extend_from_slice(name.as_bytes());
            }
        }
        put_int(&mut out, 0, 7, value.len());
        out.extend_from_slice(value.as_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn rfc7541_c4_requests_with_huffman() {
        let mut d = Decoder::default();
        let h = d.decode(&hex("8286 8441 8cf1 e3c2 e5f2 3a6b a0ab 90f4 ff")).unwrap();
        assert_eq!(h[3], (":authority".into(), "www.example.com".into()));
        let h = d.decode(&hex("8286 84be 5886 a8eb 1064 9cbf")).unwrap();
        assert_eq!(h[3], (":authority".into(), "www.example.com".into()));
        assert_eq!(h[4], ("cache-control".into(), "no-cache".into()));
        let h = d.decode(&hex("8287 85bf 4088 25a8 49e9 5ba9 7d7f 8925 a849 e95b b8e8 b4bf")).unwrap();
        assert_eq!(h[1], (":scheme".into(), "https".into()));
        assert_eq!(h[2], (":path".into(), "/index.html".into()));
        assert_eq!(h[4], ("custom-key".into(), "custom-value".into()));
        assert_eq!(d.table.len(), 3);
    }

    #[test]
    fn roundtrip() {
        let enc = encode(&[(":method", "POST"), (":path", "/moby.buildkit.v1.Control/Solve"), ("content-type", "application/grpc"), ("x-custom", "v")]);
        let h = Decoder::default().decode(&enc).unwrap();
        assert_eq!(h[0].1, "POST");
        assert_eq!(h[1].1, "/moby.buildkit.v1.Control/Solve");
        assert_eq!(h[3], ("x-custom".into(), "v".into()));
    }
}
