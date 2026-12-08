//! QUIC v1 invariant and version-specific headers, before header protection.
#![forbid(unsafe_code)]
pub use super::frames::Frame;
use super::{invalid, Result};
pub const MAX_VARINT: u64 = (1 << 62) - 1;

pub fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (a, b) = input.split_at_checked(n).ok_or_else(|| invalid("truncated QUIC input"))?;
    *input = b;
    Ok(a)
}
pub fn varint(input: &mut &[u8]) -> Result<u64> {
    let n = 1 << (input.first().ok_or_else(|| invalid("missing varint"))? >> 6);
    let bytes = take(input, n)?;
    Ok(bytes[1..].iter().fold(u64::from(bytes[0] & 63), |a, b| a << 8 | u64::from(*b)))
}
pub fn put(out: &mut Vec<u8>, v: u64) -> Result<()> {
    let (n, tag) = match v {
        0..=63 => (1, 0),
        64..=16383 => (2, 1),
        16384..=1073741823 => (4, 2),
        _ if v <= MAX_VARINT => (8, 3),
        _ => return Err(invalid("varint overflow")),
    };
    let mut b = v.to_be_bytes();
    b[8 - n] |= tag << 6;
    out.extend_from_slice(&b[8 - n..]);
    Ok(())
}
pub(crate) fn vector<'a>(input: &mut &'a [u8]) -> Result<&'a [u8]> {
    let len = usize::try_from(varint(input)?).map_err(|_| invalid("length overflow"))?;
    take(input, len)
}
pub(crate) fn put_vec(out: &mut Vec<u8>, data: &[u8]) -> Result<()> {
    put(out, data.len() as u64)?;
    out.extend_from_slice(data);
    Ok(())
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Initial,
    ZeroRtt,
    Handshake,
    Retry,
    OneRtt,
}
#[derive(Debug)]
pub struct Header<'a> {
    pub kind: Kind,
    pub dcid: &'a [u8],
    pub scid: &'a [u8],
    pub token: &'a [u8],
    pub pn_offset: usize,
    pub packet_len: usize,
}
fn cid<'a>(b: &mut &'a [u8]) -> Result<&'a [u8]> {
    let n = take(b, 1)?[0] as usize;
    if n > 20 {
        return Err(invalid("CID too long"));
    }
    take(b, n)
}
impl<'a> Header<'a> {
    pub fn parse(packet: &'a [u8], short_cid_len: usize) -> Result<Self> {
        Self::parse_with_grease(packet, short_cid_len, false)
    }
    pub fn parse_with_grease(packet: &'a [u8], short_cid_len: usize, allow_grease_bit: bool) -> Result<Self> {
        let mut b = packet;
        let first = take(&mut b, 1)?[0];
        if !allow_grease_bit && first & 0x40 == 0 {
            return Err(invalid("missing fixed bit"));
        }
        if first & 0x80 == 0 {
            if short_cid_len > 20 {
                return Err(invalid("CID too long"));
            }
            let dcid = take(&mut b, short_cid_len)?;
            return Ok(Self {
                kind: Kind::OneRtt,
                dcid,
                scid: &[],
                token: &[],
                pn_offset: packet.len() - b.len(),
                packet_len: packet.len(),
            });
        }
        if take(&mut b, 4)? != [0, 0, 0, 1] {
            return Err(invalid("unsupported QUIC version"));
        }
        let dcid = cid(&mut b)?;
        let scid = cid(&mut b)?;
        let kind = match first >> 4 & 3 {
            0 => Kind::Initial,
            1 => Kind::ZeroRtt,
            2 => Kind::Handshake,
            _ => Kind::Retry,
        };
        if kind == Kind::Retry {
            let n = b.len().checked_sub(16).ok_or_else(|| invalid("missing Retry integrity tag"))?;
            return Ok(Self {
                kind,
                dcid,
                scid,
                token: &b[..n],
                pn_offset: packet.len() - 16,
                packet_len: packet.len(),
            });
        }
        let token = if kind == Kind::Initial { vector(&mut b)? } else { &[] };
        let length = usize::try_from(varint(&mut b)?).map_err(|_| invalid("packet length overflow"))?;
        let pn_offset = packet.len() - b.len();
        take(&mut b, length)?;
        Ok(Self { kind, dcid, scid, token, pn_offset, packet_len: pn_offset + length })
    }
}
/// Emit the unprotected header, including the low packet-number bytes.
#[allow(clippy::too_many_arguments)]
pub fn header(
    kind: Kind,
    dcid: &[u8],
    scid: &[u8],
    token: &[u8],
    pn: u64,
    pn_len: usize,
    sealed_len: usize,
    phase: bool,
) -> Result<Vec<u8>> {
    if dcid.len() > 20 || scid.len() > 20 || !(1..=4).contains(&pn_len) || pn > MAX_VARINT {
        return Err(invalid("invalid QUIC header"));
    }
    let mut out = Vec::new();
    if kind == Kind::OneRtt {
        out.push(0x40 | (u8::from(phase) << 2) | (pn_len - 1) as u8);
        out.extend_from_slice(dcid);
    } else {
        let tag = match kind {
            Kind::Initial => 0,
            Kind::ZeroRtt => 1,
            Kind::Handshake => 2,
            Kind::Retry => 3,
            _ => unreachable!(),
        };
        out.push(0xc0 | tag << 4 | (pn_len - 1) as u8);
        out.extend_from_slice(&1u32.to_be_bytes());
        for id in [dcid, scid] {
            out.push(id.len() as u8);
            out.extend_from_slice(id);
        }
        if kind == Kind::Retry {
            out.extend_from_slice(token);
            return Ok(out);
        }
        if kind == Kind::Initial {
            put_vec(&mut out, token)?;
        }
        put(&mut out, (sealed_len as u64).checked_add(pn_len as u64).ok_or_else(|| invalid("length overflow"))?)?;
    }
    out.extend_from_slice(&pn.to_be_bytes()[8 - pn_len..]);
    Ok(out)
}
pub fn reconstruct(expected: u64, low: u32, len: usize) -> Result<u64> {
    if !(1..=4).contains(&len) || expected > MAX_VARINT + 1 {
        return Err(invalid("bad packet number"));
    }
    let window = 1u64 << (8 * len);
    if u64::from(low) >= window {
        return Err(invalid("bad truncated packet number"));
    }
    let mut n = (expected & !(window - 1)) | u64::from(low);
    if n + window / 2 <= expected && n <= MAX_VARINT - window {
        n += window;
    } else if n > expected + window / 2 && n >= window {
        n -= window;
    }
    if n > MAX_VARINT {
        return Err(invalid("packet number overflow"));
    }
    Ok(n)
}
