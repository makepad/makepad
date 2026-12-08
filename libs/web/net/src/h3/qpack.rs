//! Zero-capacity QPACK. Both peers can decode field sections immediately.
pub use super::static_table::STATIC_TABLE;
use crate::{
    hpack::{huffman, read_int, read_string, write_int, write_string},
    Headers, NetError, NetLimits,
};
const BAD: NetError = NetError::InvalidHttp("invalid QPACK field section");
fn entry(index: usize) -> Result<(&'static str, &'static str), NetError> {
    STATIC_TABLE.get(index).copied().ok_or(BAD)
}
pub fn encode(fields: &Headers) -> Result<Vec<u8>, NetError> {
    let mut out = vec![0, 0];
    for (name, value) in fields {
        if !name.is_ascii() {
            return Err(BAD);
        }
        let sensitive = matches!(name.as_str(), "authorization" | "proxy-authorization" | "cookie" | "set-cookie");
        if !sensitive {
            if let Some(i) = STATIC_TABLE.iter().position(|&(k, v)| k == name && v == value) {
                write_int(&mut out, 0xc0, 6, i);
                continue;
            }
        }
        if let Some(i) = STATIC_TABLE.iter().position(|&(k, _)| k == name) {
            write_int(&mut out, 0x50 | (u8::from(sensitive) << 5), 4, i);
        } else {
            let bytes = name.as_bytes();
            let n = huffman::encoded_len(bytes);
            let tag = 0x20 | (u8::from(sensitive) << 4);
            if n < bytes.len() {
                write_int(&mut out, tag | 8, 3, n);
                huffman::encode(bytes, &mut out);
            } else {
                write_int(&mut out, tag, 3, bytes.len());
                out.extend(bytes);
            }
        }
        let bytes: Result<Vec<_>, _> = value.chars().map(|c| u8::try_from(c as u32)).collect();
        write_string(&mut out, &bytes.map_err(|_| BAD)?);
    }
    Ok(out)
}
pub fn decode(mut b: &[u8], limits: &NetLimits) -> Result<Headers, NetError> {
    if read_int(&mut b, 8)? != 0 || b.first().is_none_or(|v| v & 128 != 0) {
        return Err(BAD);
    }
    read_int(&mut b, 7)?;
    let mut fields = Vec::new();
    let mut budget = limits.max_head_bytes;
    while let Some(&first) = b.first() {
        if fields.len() >= limits.max_headers {
            return Err(NetError::HeadersTooLarge);
        }
        budget = budget.checked_sub(32).ok_or(NetError::HeadersTooLarge)?;
        let (name, indexed) = if first & 0xc0 == 0xc0 {
            let (n, v) = entry(read_int(&mut b, 6)?)?;
            (n.to_owned(), Some(v))
        } else if first & 0xd0 == 0x50 {
            (entry(read_int(&mut b, 4)?)?.0.to_owned(), None)
        } else if first & 0xe0 == 0x20 {
            let n = read_int(&mut b, 3)?;
            let (name, rest) = b.split_at_checked(n).ok_or(BAD)?;
            b = rest;
            let name = if first & 8 != 0 {
                huffman::decode(name, budget)?.ok_or(NetError::HeadersTooLarge)?
            } else if n <= budget {
                name.to_vec()
            } else {
                return Err(NetError::HeadersTooLarge);
            };
            if !name.is_ascii() {
                return Err(BAD);
            }
            (String::from_utf8(name).map_err(|_| BAD)?, None)
        } else {
            return Err(BAD);
        };
        budget = budget.checked_sub(name.len()).ok_or(NetError::HeadersTooLarge)?;
        let (value, n) = if let Some(v) = indexed {
            (v.to_owned(), v.len())
        } else {
            let v = read_string(&mut b, budget)?.ok_or(NetError::HeadersTooLarge)?;
            let n = v.len();
            (v.into_iter().map(char::from).collect(), n)
        };
        budget = budget.checked_sub(n).ok_or(NetError::HeadersTooLarge)?;
        fields.push((name, value));
    }
    Ok(fields)
}
/// Capacity zero permits only a zero capacity update. Section acknowledgments
/// and insert count increments cannot refer to anything in this configuration.
pub(crate) fn instructions(encoder: bool, buf: &mut Vec<u8>) -> Result<(), NetError> {
    let mut pos = 0;
    while pos < buf.len() {
        let mut b = &buf[pos..];
        let first = b[0];
        let bits = if encoder && first & 0xe0 == 0x20 {
            5
        } else if !encoder && first & 0xc0 == 0x40 {
            6
        } else {
            return Err(BAD);
        };
        if first & ((1 << bits) - 1) == (1 << bits) - 1 && !b[1..].iter().any(|c| c & 128 == 0) {
            if b.len() > 10 {
                return Err(BAD);
            }
            break;
        }
        let n = read_int(&mut b, bits)?;
        if encoder && n != 0 || !encoder && n as u64 > crate::quic::wire::MAX_VARINT {
            return Err(BAD);
        }
        pos = buf.len() - b.len();
    }
    buf.drain(..pos);
    Ok(())
}
