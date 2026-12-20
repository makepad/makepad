//! CTAP2 canonical CBOR. Definite lengths and shortest-form integers only.
//! Keys are ordered by their encoded form. Strings borrow the original frame.
use crate::{Error::Data, Result};

#[derive(Debug, PartialEq)]
pub(crate) enum Value<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    Text(&'a str),
    Bool(bool),
    Map(Vec<(Self, Self)>),
    Array(Vec<Self>),
}
use Value::*;

fn head(out: &mut Vec<u8>, major: u8, n: u64) {
    let (a, width) = match n {
        0..=23 => (n as u8, 0),
        24..=255 => (24, 1),
        256..=65535 => (25, 2),
        65536..=4294967295 => (26, 4),
        _ => (27, 8),
    };
    out.push(major << 5 | a);
    out.extend_from_slice(&n.to_be_bytes()[8 - width..]);
}

impl<'a> Value<'a> {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![];
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Int(v) if *v < 0 => head(out, 1, !*v as u64),
            Int(v) => head(out, 0, *v as u64),
            Bytes(b) => { head(out, 2, b.len() as u64); out.extend_from_slice(b); }
            Text(s) => { head(out, 3, s.len() as u64); out.extend_from_slice(s.as_bytes()); }
            Bool(b) => out.push(0xf4 + u8::from(*b)),
            Array(items) => {
                head(out, 4, items.len() as u64);
                for item in items { item.write(out); }
            }
            Map(entries) => {
                head(out, 5, entries.len() as u64);
                let mut ordered: Vec<_> = entries.iter().map(|(k, v)| (k.encode(), v)).collect();
                ordered.sort_by(|a, b| a.0.cmp(&b.0));
                for (key, value) in ordered { out.extend(key); value.write(out); }
            }
        }
    }

    pub fn bytes(&self) -> Result<&'a [u8]> {
        match self { Bytes(b) => Ok(b), _ => Err(Data) }
    }
    pub fn text(&self) -> Result<&'a str> {
        match self { Text(s) => Ok(s), _ => Err(Data) }
    }
    pub fn entries(&self) -> Result<&[(Self, Self)]> {
        match self { Map(v) => Ok(v), _ => Err(Data) }
    }
    pub fn items(&self) -> Result<&[Self]> {
        match self { Array(v) => Ok(v), _ => Err(Data) }
    }
    pub fn find(&self, key: Self) -> Option<&Self> {
        self.entries().ok()?.iter().find(|(k, _)| k == &key).map(|p| &p.1)
    }
    pub fn get(&self, key: Self) -> Result<&Self> { self.find(key).ok_or(Data) }
}

pub fn take<'a>(src: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (bytes, rest) = src.split_at_checked(n).ok_or(Data)?;
    *src = rest;
    Ok(bytes)
}

pub fn decode(mut src: &[u8]) -> Result<Value<'_>> {
    let value = read(&mut src, 0)?;
    if !src.is_empty() { return Err(Data); }
    Ok(value)
}

fn read<'a>(src: &mut &'a [u8], depth: usize) -> Result<Value<'a>> {
    let b = take(src, 1)?[0];
    let major = b >> 5;
    let n = match b & 31 {
        v @ 0..=23 => v as u64,
        v @ 24..=27 => {
            let width = 1 << (v - 24);
            let mut bytes = [0; 8];
            bytes[8 - width..].copy_from_slice(take(src, width)?);
            let n = u64::from_be_bytes(bytes);
            if n < [24, 256, 65536, 1u64 << 32][usize::from(v - 24)] { return Err(Data); }
            n
        }
        _ => return Err(Data),
    };
    if major < 2 {
        let value = i64::try_from(n).map_err(|_| Data)?;
        return Ok(Int(if major == 0 { value } else { !value }));
    }
    let n = usize::try_from(n).map_err(|_| Data)?;
    match major {
        2 => Ok(Bytes(take(src, n)?)),
        3 => Ok(Text(std::str::from_utf8(take(src, n)?).map_err(|_| Data)?)),
        // CTAP permits at most four nested containers.
        4 if depth < 4 => {
            let mut values = vec![];
            for _ in 0..n { values.push(read(src, depth + 1)?); }
            Ok(Array(values))
        }
        5 if depth < 4 => {
            let mut entries = vec![];
            let mut prev = &[][..];
            for _ in 0..n {
                let start = *src;
                let key = read(src, depth + 1)?;
                let encoded = &start[..start.len() - src.len()];
                if encoded <= prev { return Err(Data); }
                prev = encoded;
                entries.push((key, read(src, depth + 1)?));
            }
            Ok(Map(entries))
        }
        7 if n == 20 || n == 21 => Ok(Bool(n == 21)),
        _ => Err(Data),
    }
}

#[test]
fn rejects_noncanonical_truncated_duplicate_and_trailing() {
    let message = Map(vec![(Int(0), Text("é")), (Int(-1), Bytes(&[0x01]))]);
    assert_eq!(decode(&message.encode()).unwrap(), message);
    for v in [&[0x18, 1][..], &[0x42, 0], &[0xa2, 1, 2, 1, 3], &[0x7f], &[0x80, 0], &[0x61, 0xff],
        &[0x81, 0x81, 0x81, 0x81, 0x81, 0], &[0xa2, 2, 0, 1, 0]]
    {
        assert_eq!(decode(v), Err(Data));
    }
}
