use anyhow::{anyhow, bail, Result};
use std::collections::BTreeMap;

#[derive(Default)]
pub struct Writer {
    pub buf: Vec<u8>,
}

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

impl Writer {
    pub fn new() -> Writer {
        Writer::default()
    }

    fn key(&mut self, field: u32, wire: u8) {
        varint(&mut self.buf, ((field as u64) << 3) | wire as u64);
    }

    pub fn uint(&mut self, field: u32, v: u64) -> &mut Self {
        if v != 0 {
            self.key(field, 0);
            varint(&mut self.buf, v);
        }
        self
    }

    pub fn int(&mut self, field: u32, v: i64) -> &mut Self {
        self.uint(field, v as u64)
    }

    pub fn bool(&mut self, field: u32, v: bool) -> &mut Self {
        self.uint(field, v as u64)
    }

    pub fn bytes(&mut self, field: u32, v: &[u8]) -> &mut Self {
        if !v.is_empty() {
            self.key(field, 2);
            varint(&mut self.buf, v.len() as u64);
            self.buf.extend_from_slice(v);
        }
        self
    }

    pub fn str(&mut self, field: u32, v: &str) -> &mut Self {
        self.bytes(field, v.as_bytes())
    }

    pub fn msg(&mut self, field: u32, v: &[u8]) -> &mut Self {
        self.key(field, 2);
        varint(&mut self.buf, v.len() as u64);
        self.buf.extend_from_slice(v);
        self
    }

    pub fn map(&mut self, field: u32, m: &BTreeMap<String, String>) -> &mut Self {
        for (k, v) in m {
            let e = Writer::new().str(1, k).str(2, v).done();
            self.msg(field, &e);
        }
        self
    }

    pub fn map_bytes(&mut self, field: u32, m: &BTreeMap<String, Vec<u8>>) -> &mut Self {
        for (k, v) in m {
            let e = Writer::new().str(1, k).bytes(2, v).done();
            self.msg(field, &e);
        }
        self
    }

    pub fn done(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }
}

pub enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed64(u64),
    Fixed32(u32),
}

impl<'a> Value<'a> {
    pub fn uint(&self) -> u64 {
        match self {
            Value::Varint(v) | Value::Fixed64(v) => *v,
            Value::Fixed32(v) => *v as u64,
            Value::Bytes(_) => 0,
        }
    }

    pub fn bytes(&self) -> &'a [u8] {
        match self {
            Value::Bytes(b) => b,
            _ => &[],
        }
    }

    pub fn string(&self) -> String {
        String::from_utf8_lossy(self.bytes()).to_string()
    }
}

pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let b = *buf.get(*pos).ok_or_else(|| anyhow!("protobuf: truncated varint"))?;
        *pos += 1;
        v |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(v);
        }
    }
    bail!("protobuf: varint overflow")
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Reader<'a> {
        Reader { buf, pos: 0 }
    }

    pub fn next(&mut self) -> Result<Option<(u32, Value<'a>)>> {
        if self.pos >= self.buf.len() {
            return Ok(None);
        }
        let key = read_varint(self.buf, &mut self.pos)?;
        let field = (key >> 3) as u32;
        let v = match key & 7 {
            0 => Value::Varint(read_varint(self.buf, &mut self.pos)?),
            1 => {
                let b = self.take(8)?;
                Value::Fixed64(u64::from_le_bytes(b.try_into().unwrap()))
            }
            2 => {
                let n = read_varint(self.buf, &mut self.pos)? as usize;
                Value::Bytes(self.take(n)?)
            }
            5 => {
                let b = self.take(4)?;
                Value::Fixed32(u32::from_le_bytes(b.try_into().unwrap()))
            }
            w => bail!("protobuf: unsupported wire type {}", w),
        };
        Ok(Some((field, v)))
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).filter(|e| *e <= self.buf.len()).ok_or_else(|| anyhow!("protobuf: truncated field"))?;
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }
}

pub fn map_entry(b: &[u8]) -> Result<(String, Vec<u8>)> {
    let mut r = Reader::new(b);
    let (mut k, mut v) = (String::new(), Vec::new());
    while let Some((f, val)) = r.next()? {
        match f {
            1 => k = val.string(),
            2 => v = val.bytes().to_vec(),
            _ => {}
        }
    }
    Ok((k, v))
}

pub fn timestamp(nanos: i128) -> Vec<u8> {
    Writer::new().int(1, (nanos / 1_000_000_000) as i64).int(2, (nanos % 1_000_000_000) as i64).done()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut m = BTreeMap::new();
        m.insert("k".to_string(), "v".to_string());
        let b = Writer::new().str(1, "ref").uint(3, 300).map(7, &m).msg(9, &[]).done();
        let mut r = Reader::new(&b);
        let (f, v) = r.next().unwrap().unwrap();
        assert_eq!((f, v.string()), (1, "ref".to_string()));
        let (f, v) = r.next().unwrap().unwrap();
        assert_eq!((f, v.uint()), (3, 300));
        let (f, v) = r.next().unwrap().unwrap();
        assert_eq!(f, 7);
        assert_eq!(map_entry(v.bytes()).unwrap(), ("k".to_string(), b"v".to_vec()));
        let (f, v) = r.next().unwrap().unwrap();
        assert_eq!((f, v.bytes().len()), (9, 0));
        assert!(r.next().unwrap().is_none());
    }
}
