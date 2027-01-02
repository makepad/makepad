//! QPACK (RFC 9204). The encoder uses the static table alone, so a peer can decode its sections
//! immediately; the decoder has the dynamic table of the capacity it advertises.
pub use super::static_table::STATIC_TABLE;
use crate::{
    hpack::{
        credential_field, huffman, read_int, read_prefixed_string, read_string,
        write_int, write_prefixed_string, write_string,
    },
    http::latin1,
    Headers, NetError, NetLimits,
};
use makepad_compact_str::CompactStr;
use std::collections::VecDeque;
const BAD: NetError = NetError::InvalidHttp("invalid QPACK field section");
fn entry(index: usize) -> Result<(&'static str, &'static str), NetError> {
    STATIC_TABLE.get(index).copied().ok_or(BAD)
}
pub fn encode(fields: &Headers) -> Result<Vec<u8>, NetError> { encode_with(fields, true) }

/// `guard` asks proxies never to index credentials (§4.5.4). Chromium does not.
pub(crate) fn encode_with(fields: &Headers, guard: bool) -> Result<Vec<u8>, NetError> {
    let mut out = vec![0, 0];
    for (name, value) in fields {
        if !name.is_ascii() {
            return Err(BAD);
        }
        let sensitive = guard && credential_field(name.as_bytes());
        if !sensitive {
            if let Some(i) = STATIC_TABLE.iter().position(|&(k, v)| name == k && value == v) {
                write_int(&mut out, 0xc0, 6, i);
                continue;
            }
        }
        if let Some(i) = STATIC_TABLE.iter().position(|&(k, _)| name == k) {
            write_int(&mut out, 0x50 | (u8::from(sensitive) << 5), 4, i);
        } else {
            let tag = 0x20 | (u8::from(sensitive) << 4);
            write_prefixed_string(&mut out, tag, 3, name.as_bytes());
        }
        if value.is_ascii() {
            write_string(&mut out, value.as_bytes());
        } else {
            let bytes: Result<Vec<_>, _> = value.chars().map(|c| u8::try_from(c as u32)).collect();
            write_string(&mut out, &bytes.map_err(|_| BAD)?);
        }
    }
    Ok(out)
}
/// Decodes a section that has no dynamic references.
pub fn decode(b: &[u8], limits: &NetLimits) -> Result<Headers, NetError> {
    match Decoder::default().decode(0, b, limits)? {
        Section::Fields(fields, _) => Ok(fields),
        Section::Blocked(_) => Err(BAD),
    }
}

pub(crate) enum Section {
    Fields(Headers, usize),
    /// The insert count the table must reach first.
    Blocked(u64),
}

#[derive(Default)]
pub(crate) struct Decoder {
    /// The advertised capacity, in bytes. The peer sets the one in use.
    limit: usize,
    capacity: usize,
    size: usize,
    /// Oldest first.
    entries: VecDeque<(CompactStr, CompactStr)>,
    inserted: u64,
    /// The insert count the peer knows to have arrived.
    reported: u64,
    /// Instructions for the peer, to go out on the decoder stream.
    pub feedback: Vec<u8>,
}

impl Decoder {
    pub fn new(limit: usize) -> Self { Self { limit, ..Self::default() } }

    pub fn inserted(&self) -> u64 { self.inserted }

    /// Tells the peer that the section of request `id`, if any, will not be decoded (§4.4.2).
    pub fn cancel(&mut self, id: u64) {
        if self.limit != 0 { write_int(&mut self.feedback, 0x40, 6, id as usize); }
    }

    fn entry(&self, absolute: u64) -> Option<&(CompactStr, CompactStr)> {
        let first = self.inserted - self.entries.len() as u64;
        self.entries.get(usize::try_from(absolute.checked_sub(first)?).ok()?)
    }

    /// The insert count a section needs (§4.5.1.1), from the wrapped form on the wire.
    fn required(&self, encoded: u64) -> Option<u64> {
        if encoded == 0 { return Some(0); }
        let max_entries = self.limit as u64 / 32;
        let range = 2 * max_entries;
        if encoded > range { return None; }
        let max = self.inserted + max_entries;
        let required = max / range * range + encoded - 1;
        if required <= max { Some(required).filter(|n| *n != 0) } else { required.checked_sub(range).filter(|n| *n != 0) }
    }

    pub fn decode(&mut self, id: u64, mut b: &[u8], limits: &NetLimits) -> Result<Section, NetError> {
        let required = self.required(read_int(&mut b, 8)? as u64).ok_or(BAD)?;
        let below = b.first().ok_or(BAD)? & 128 != 0;
        let delta = read_int(&mut b, 7)? as u64;
        let base = if below { required.checked_sub(delta).and_then(|n| n.checked_sub(1)) } else { required.checked_add(delta) };
        let base = base.ok_or(BAD)?;
        if required > self.inserted { return Ok(Section::Blocked(required)); }
        let before = |n: usize| base.checked_sub(n as u64).and_then(|n| n.checked_sub(1));
        let after = |n: usize| base.checked_add(n as u64);
        let dynamic = |at: Option<u64>| at.filter(|n| *n < required).and_then(|n| self.entry(n)).ok_or(BAD);

        let mut fields = Vec::new();
        let mut budget = limits.max_head_bytes;
        while let Some(&first) = b.first() {
            if fields.len() >= limits.max_headers {
                return Err(NetError::HeadersTooLarge);
            }
            budget = budget.checked_sub(32).ok_or(NetError::HeadersTooLarge)?;
            let (name, indexed) = match first {
                0xc0.. => {
                    let (n, v) = entry(read_int(&mut b, 6)?)?;
                    (CompactStr::from_static(n), Some(CompactStr::from_static(v)))
                }
                0x80.. => {
                    let (n, v) = dynamic(before(read_int(&mut b, 6)?))?.clone();
                    (n, Some(v))
                }
                0x40.. if first & 0x10 != 0 => (CompactStr::from_static(entry(read_int(&mut b, 4)?)?.0), None),
                0x40.. => (dynamic(before(read_int(&mut b, 4)?))?.0.clone(), None),
                0x20.. => {
                    let name = read_prefixed_string(&mut b, 3, budget, BAD)?
                        .ok_or(NetError::HeadersTooLarge)?;
                    if !name.is_ascii() {
                        return Err(BAD);
                    }
                    (latin1(&name), None)
                }
                0x10.. => {
                    let (n, v) = dynamic(after(read_int(&mut b, 4)?))?.clone();
                    (n, Some(v))
                }
                _ => (dynamic(after(read_int(&mut b, 3)?))?.0.clone(), None),
            };
            budget = budget.checked_sub(name.len()).ok_or(NetError::HeadersTooLarge)?;
            let value = match indexed {
                Some(value) => value,
                None => latin1(&read_string(&mut b, budget)?.ok_or(NetError::HeadersTooLarge)?),
            };
            budget = budget.checked_sub(value.chars().count()).ok_or(NetError::HeadersTooLarge)?;
            fields.push((name, value));
        }
        if required != 0 {
            write_int(&mut self.feedback, 0x80, 7, id as usize);
            self.reported = self.reported.max(required);
        }
        if self.reported < self.inserted {
            write_int(&mut self.feedback, 0, 6, (self.inserted - self.reported) as usize);
            self.reported = self.inserted;
        }
        Ok(Section::Fields(fields, budget))
    }

    /// Takes the complete encoder-stream instructions off the front of `buf`.
    pub fn instructions(&mut self, buf: &mut Vec<u8>) -> Result<(), NetError> {
        let mut used = 0;
        while let Some(n) = self.instruction(&buf[used..])? { used += n; }
        buf.drain(..used);
        Ok(())
    }

    /// Carries out the first instruction in `input` and returns its length, when it is all there.
    fn instruction(&mut self, input: &[u8]) -> Result<Option<usize>, NetError> {
        let Some(&first) = input.first() else { return Ok(None) };
        let mut b = input;
        let Some(n) = partial_int(&mut b, if first >= 0x80 { 6 } else { 5 })? else { return Ok(None) };
        let relative = |n: usize| {
            self.inserted.checked_sub(n as u64).and_then(|n| n.checked_sub(1)).and_then(|at| self.entry(at)).ok_or(BAD)
        };
        let name = match first {
            0xc0.. => CompactStr::from_static(entry(n)?.0),
            0x80.. => relative(n)?.0.clone(),
            0x40.. => match self.text(&mut b, n, first & 0x20 != 0)? {
                Some(name) if name.is_ascii() => name,
                Some(_) => return Err(BAD),
                None => return Ok(None),
            },
            0x20.. => {
                if n > self.limit { return Err(BAD); }
                self.capacity = n;
                self.evict(n);
                return Ok(Some(input.len() - b.len()));
            }
            _ => {
                let (name, value) = relative(n)?.clone();
                self.insert(name, value)?;
                return Ok(Some(input.len() - b.len()));
            }
        };
        let Some(&first) = b.first() else { return Ok(None) };
        let Some(n) = partial_int(&mut b, 7)? else { return Ok(None) };
        let Some(value) = self.text(&mut b, n, first & 0x80 != 0)? else { return Ok(None) };
        self.insert(name, value)?;
        Ok(Some(input.len() - b.len()))
    }

    fn text(&self, b: &mut &[u8], n: usize, huffman: bool) -> Result<Option<CompactStr>, NetError> {
        // No string that fits the table is longer, even at Huffman's 30 bits for a byte.
        if n / 4 > self.capacity { return Err(BAD); }
        let Some(bytes) = b.split_off(..n) else { return Ok(None) };
        Ok(Some(if huffman { latin1(&huffman::decode(bytes, self.capacity)?.ok_or(BAD)?) } else { latin1(bytes) }))
    }

    fn insert(&mut self, name: CompactStr, value: CompactStr) -> Result<(), NetError> {
        let size = entry_size(&name, &value);
        self.evict(self.capacity.checked_sub(size).ok_or(BAD)?);
        self.size += size;
        self.entries.push_back((name, value));
        self.inserted += 1;
        Ok(())
    }

    /// Drops the oldest entries until at most `size` bytes are in use.
    fn evict(&mut self, size: usize) {
        while self.size > size {
            let (name, value) = self.entries.pop_front().unwrap();
            self.size -= entry_size(&name, &value);
        }
    }
}

/// The size of §3.2.1. A value holds one character for each of its bytes.
fn entry_size(name: &str, value: &str) -> usize { name.len() + value.chars().count() + 32 }

/// A prefixed integer, or `None` while the end of it is still on its way.
fn partial_int(b: &mut &[u8], bits: u8) -> Result<Option<usize>, NetError> {
    let full = (1u8 << bits) - 1;
    if b[0] & full == full && b[1..].iter().take(10).all(|c| c & 128 != 0) {
        return if b.len() > 10 { Err(BAD) } else { Ok(None) };
    }
    read_int(b, bits).map(Some)
}

/// Takes the peer's decoder-stream instructions off the front of `buf`. Its acknowledgments and
/// increments would be about inserts, which the static encoder never makes.
pub(crate) fn feedback(buf: &mut Vec<u8>) -> Result<(), NetError> {
    let mut b = buf.as_slice();
    while let Some(&first) = b.first() {
        if first & 0xc0 != 0x40 { return Err(BAD); }
        match partial_int(&mut b, 6)? {
            Some(n) if n as u64 > crate::quic::wire::MAX_VARINT => return Err(BAD),
            Some(_) => {}
            None => break,
        }
    }
    let used = buf.len() - b.len();
    buf.drain(..used);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(decoder: &mut Decoder, id: u64, section: &[u8]) -> Result<Headers, NetError> {
        match decoder.decode(id, section, &NetLimits::default())? {
            Section::Fields(fields, _) => Ok(fields),
            Section::Blocked(n) => panic!("blocked on insert {n}"),
        }
    }
    fn feed(decoder: &mut Decoder, bytes: &[u8]) -> Result<(), NetError> {
        // One byte at a time: nothing may happen before an instruction is whole.
        let mut buf = Vec::new();
        for &byte in bytes {
            buf.push(byte);
            decoder.instructions(&mut buf)?;
        }
        assert!(buf.is_empty());
        Ok(())
    }
    fn pair(name: &str, value: &str) -> (CompactStr, CompactStr) { (name.into(), value.into()) }

    #[test]
    fn literal_prefixes_and_latin1_octets() -> Result<(), NetError> {
        let limits = NetLimits::default();
        let fields = vec![pair("x", "\u{c3}\u{a9}")];
        let bytes = encode(&fields)?;
        assert_eq!(bytes, [0, 0, 0x21, b'x', 2, 0xc3, 0xa9]);
        assert_eq!(decode(&bytes, &limits)?, fields);
        let fields = vec![pair("x-repeated-name", "encoded value")];
        let bytes = encode(&fields)?;
        assert_eq!(bytes[2], 0x2f, "Huffman name with a continued length");
        assert_eq!(decode(&bytes, &limits)?, fields);
        assert!(matches!(
            decode(&[0, 0, 0x22, b'x'], &limits),
            Err(NetError::InvalidHttp("invalid QPACK field section")),
        ));
        Ok(())
    }

    /// The exchange of RFC 9204 appendix B, with the capacity of 220 bytes it uses.
    #[test]
    fn rfc9204_appendix_b_exchange() -> Result<(), NetError> {
        let mut d = Decoder::new(220);
        // B.2: two inserts with static name references, then a section that uses both post-base.
        let section = [0x03, 0x81, 0x10, 0x11];
        assert!(matches!(d.decode(4, &section, &NetLimits::default())?, Section::Blocked(2)));
        feed(&mut d, b"\x3f\xbd\x01\xc0\x0fwww.example.com\xc1\x0c/sample/path")?;
        assert_eq!(fields(&mut d, 4, &section)?, [pair(":authority", "www.example.com"), pair(":path", "/sample/path")]);
        assert_eq!(std::mem::take(&mut d.feedback), [0x84]);
        // B.3: a literal name. The increment goes out with the next section here.
        feed(&mut d, b"\x4acustom-key\x0ccustom-value")?;
        assert_eq!((d.inserted(), d.size), (3, 160));
        // B.4: a duplicate of the authority, then indexed lines before the base.
        feed(&mut d, &[0x02])?;
        assert_eq!((d.inserted(), d.size), (4, 217));
        assert_eq!(fields(&mut d, 8, &[0x05, 0x00, 0x80, 0xc1, 0x81])?,
            [pair(":authority", "www.example.com"), pair(":path", "/"), pair("custom-key", "custom-value")]);
        assert_eq!(std::mem::take(&mut d.feedback), [0x88]);
        // B.5: a dynamic name reference whose insertion evicts the oldest entry.
        feed(&mut d, b"\x81\x0dcustom-value2")?;
        assert_eq!((d.inserted(), d.size, d.entries.len()), (5, 215, 4));
        assert_eq!(fields(&mut d, 12, &[0, 0, 0xd1])?, [pair(":method", "GET")]);
        assert_eq!(std::mem::take(&mut d.feedback), [0x01], "the insert is reported without a section that uses it");
        // The evicted entry, and one the section's insert count does not cover.
        assert!(fields(&mut d, 16, &[0x06, 0x00, 0x84]).is_err());
        assert!(fields(&mut d, 16, &[0x05, 0x00, 0x10]).is_err());
        d.cancel(16);
        assert_eq!(d.feedback, [0x50]);
        Ok(())
    }

    #[test]
    fn rejects_instructions_the_table_cannot_hold() {
        for bytes in [
            &b"\x3f\xbe\x01"[..],                    // a capacity over the limit of 220
            b"\xc0\x01a",                             // an insert at capacity zero
            b"\x3e\xc0\x00",                         // an entry of 42 bytes in 30
            b"\x3f\xbd\x01\x00",                    // a duplicate of nothing
            b"\x3f\xbd\x01\xc0\x7f\xff\xff\x7f", // a value that can never fit
            b"\x3f\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff",
        ] {
            assert!(Decoder::new(220).instructions(&mut bytes.to_vec()).is_err(), "{bytes:x?}");
        }
        // An insert count that no table of the advertised capacity can have.
        assert!(Decoder::new(220).decode(0, &[0x0f, 0], &NetLimits::default()).is_err());
        assert!(decode(&[2, 0, 0x80], &NetLimits::default()).is_err());
        assert!(feedback(&mut vec![0x84]).is_err() && feedback(&mut vec![0x01]).is_err());
        let mut partial = vec![0x44, 0x7f];
        assert!(feedback(&mut partial).is_ok());
        assert_eq!(partial, [0x7f]);
    }
}
