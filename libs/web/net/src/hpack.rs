//! HPACK compression contexts, one for each direction of an HTTP/2 connection.
//! Field names and values are octets. HTTP semantics are checked by the caller.
use crate::NetError;
use std::collections::VecDeque;

pub(crate) mod huffman;
#[cfg(test)]
mod tests;

pub(crate) type Field = (Vec<u8>, Vec<u8>);
type FieldRef<'a> = (&'a [u8], &'a [u8]);

pub(crate) const MAX_TABLE_SIZE: usize = 65_536;
pub(crate) const INITIAL_TABLE_SIZE: usize = 4096;
const FIELD_OVERHEAD: usize = 32;

// RFC 7541 Appendix A. Wire indices start at one.
const STATIC: [FieldRef<'static>; 61] = [
    (b":authority", b""),
    (b":method", b"GET"),
    (b":method", b"POST"),
    (b":path", b"/"),
    (b":path", b"/index.html"),
    (b":scheme", b"http"),
    (b":scheme", b"https"),
    (b":status", b"200"),
    (b":status", b"204"),
    (b":status", b"206"),
    (b":status", b"304"),
    (b":status", b"400"),
    (b":status", b"404"),
    (b":status", b"500"),
    (b"accept-charset", b""),
    (b"accept-encoding", b"gzip, deflate"),
    (b"accept-language", b""),
    (b"accept-ranges", b""),
    (b"accept", b""),
    (b"access-control-allow-origin", b""),
    (b"age", b""),
    (b"allow", b""),
    (b"authorization", b""),
    (b"cache-control", b""),
    (b"content-disposition", b""),
    (b"content-encoding", b""),
    (b"content-language", b""),
    (b"content-length", b""),
    (b"content-location", b""),
    (b"content-range", b""),
    (b"content-type", b""),
    (b"cookie", b""),
    (b"date", b""),
    (b"etag", b""),
    (b"expect", b""),
    (b"expires", b""),
    (b"from", b""),
    (b"host", b""),
    (b"if-match", b""),
    (b"if-modified-since", b""),
    (b"if-none-match", b""),
    (b"if-range", b""),
    (b"if-unmodified-since", b""),
    (b"last-modified", b""),
    (b"link", b""),
    (b"location", b""),
    (b"max-forwards", b""),
    (b"proxy-authenticate", b""),
    (b"proxy-authorization", b""),
    (b"range", b""),
    (b"referer", b""),
    (b"refresh", b""),
    (b"retry-after", b""),
    (b"server", b""),
    (b"set-cookie", b""),
    (b"strict-transport-security", b""),
    (b"transfer-encoding", b""),
    (b"user-agent", b""),
    (b"vary", b""),
    (b"via", b""),
    (b"www-authenticate", b""),
];

fn field_size(name: &[u8], value: &[u8]) -> usize {
    name.len()
        .saturating_add(value.len())
        .saturating_add(FIELD_OVERHEAD)
}

struct Table {
    entries: VecDeque<Field>,
    size: usize,
    capacity: usize,
}
impl Default for Table {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            size: 0,
            capacity: INITIAL_TABLE_SIZE,
        }
    }
}
impl Table {
    fn evict_to(&mut self, limit: usize) {
        while self.size > limit {
            let (name, value) = self.entries.pop_back().unwrap();
            self.size -= field_size(&name, &value);
        }
    }

    fn resize(&mut self, capacity: usize) {
        self.capacity = capacity;
        self.evict_to(capacity);
    }

    fn insert(&mut self, name: &[u8], value: &[u8]) {
        let size = field_size(name, value);
        self.evict_to(self.capacity.saturating_sub(size));
        if size <= self.capacity {
            self.size += size;
            self.entries.push_front((name.to_vec(), value.to_vec()));
        }
    }

    fn get(&self, index: usize) -> Result<FieldRef<'_>, NetError> {
        if let Some(&field) = index.checked_sub(1).and_then(|i| STATIC.get(i)) {
            return Ok(field);
        }
        index
            .checked_sub(STATIC.len() + 1)
            .and_then(|i| self.entries.get(i))
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
            .ok_or(NetError::InvalidHttp("invalid HPACK field index"))
    }

    // First exact match, otherwise first name match. The static table and the
    // resident dynamic table are small and have a fixed total memory bound.
    fn find(&self, name: &[u8], value: &[u8]) -> (usize, bool) {
        let mut name_index = 0;
        let dynamic = self
            .entries
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_slice()));
        for (i, (k, v)) in STATIC.iter().copied().chain(dynamic).enumerate() {
            if k == name {
                if v == value {
                    return (i + 1, true);
                }
                if name_index == 0 {
                    name_index = i + 1;
                }
            }
        }
        (name_index, false)
    }
}

fn mask(prefix_bits: u8) -> u8 {
    u8::MAX >> (8 - prefix_bits)
}

pub(crate) fn write_int(out: &mut Vec<u8>, tag: u8, prefix_bits: u8, mut n: usize) {
    let prefix = mask(prefix_bits) as usize;
    if n < prefix {
        out.push(tag | n as u8);
        return;
    }
    out.push(tag | prefix as u8);
    n -= prefix;
    while n >= 128 {
        out.push((n as u8 & 0x7f) | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

fn take_byte(input: &mut &[u8]) -> Result<u8, NetError> {
    let (&byte, rest) = input
        .split_first()
        .ok_or(NetError::InvalidHttp("truncated HPACK input"))?;
    *input = rest;
    Ok(byte)
}

pub(crate) fn read_int(input: &mut &[u8], prefix_bits: u8) -> Result<usize, NetError> {
    let prefix = mask(prefix_bits);
    let mut n = usize::from(take_byte(input)? & prefix);
    if n < usize::from(prefix) {
        return Ok(n);
    }
    let mut shift = 0;
    loop {
        let byte = take_byte(input)?;
        let part = usize::from(byte & 0x7f);
        if shift >= usize::BITS || part > (usize::MAX - n) >> shift {
            return Err(NetError::InvalidHttp("HPACK integer overflow"));
        }
        n += part << shift;
        if byte & 0x80 == 0 {
            return Ok(n);
        }
        shift += 7;
    }
}

pub(crate) fn credential_field(name: &[u8]) -> bool {
    matches!(name, b"authorization" | b"proxy-authorization" | b"cookie" | b"set-cookie")
}

pub(crate) fn write_string(out: &mut Vec<u8>, bytes: &[u8]) {
    write_prefixed_string(out, 0, 7, bytes);
}

/// QPACK literal names leave three prefix bits for the length. The Huffman bit
/// is immediately above the length in both that layout and the usual seven-bit layout.
pub(crate) fn write_prefixed_string(out: &mut Vec<u8>, tag: u8, bits: u8, bytes: &[u8]) {
    let compressed = huffman::encoded_len(bytes);
    if compressed < bytes.len() {
        write_int(out, tag | (1 << bits), bits, compressed);
        huffman::encode(bytes, out);
    } else {
        write_int(out, tag, bits, bytes.len());
        out.extend_from_slice(bytes);
    }
}

pub(crate) fn read_string(input: &mut &[u8], limit: usize) -> Result<Option<Vec<u8>>, NetError> {
    read_prefixed_string(input, 7, limit, NetError::InvalidHttp("truncated HPACK string"))
}

pub(crate) fn read_prefixed_string(
    input: &mut &[u8], bits: u8, limit: usize, truncated: NetError,
) -> Result<Option<Vec<u8>>, NetError> {
    let huffman = input.first().is_some_and(|b| b & (1 << bits) != 0);
    let len = read_int(input, bits)?;
    let bytes = input.split_off(..len).ok_or(truncated)?;
    if huffman {
        huffman::decode(bytes, limit)
    } else {
        Ok((len <= limit).then(|| bytes.to_vec()))
    }
}

#[derive(Default)]
pub(crate) struct Encoder {
    table: Table,
    pending_min: Option<usize>,
    /// Index as Chromium does: every field but the pseudo-headers that vary by request.
    pub(crate) chromium: bool,
}
impl Encoder {
    /// Apply SETTINGS_HEADER_TABLE_SIZE. The encoder can choose any capacity
    /// up to the peer's limit; bounded by the largest supported browser table.
    pub(crate) fn set_max_size(&mut self, peer_limit: usize) {
        let capacity = peer_limit.min(MAX_TABLE_SIZE);
        if capacity != self.table.capacity {
            self.table.resize(capacity);
            self.pending_min = Some(self.pending_min.unwrap_or(capacity).min(capacity));
        }
    }

    pub(crate) fn encode(&mut self, fields: &[Field]) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(min) = self.pending_min.take() {
            write_int(&mut out, 0x20, 5, min);
            if min != self.table.capacity {
                write_int(&mut out, 0x20, 5, self.table.capacity);
            }
        }
        for (name, value) in fields {
            let sensitive = !self.chromium
                && (credential_field(name) || (name == b":path" && value.contains(&b'?')));
            let (index, exact) = self.table.find(name, value);
            if exact && !sensitive {
                write_int(&mut out, 0x80, 7, index);
                continue;
            }
            let insert = if self.chromium {
                name.first() != Some(&b':') || name == b":authority"
            } else {
                !sensitive && field_size(name, value) <= self.table.capacity
            };
            let (tag, bits) = if sensitive {
                (0x10, 4)
            } else if insert {
                (0x40, 6)
            } else {
                (0, 4)
            };
            write_int(&mut out, tag, bits, index);
            if index == 0 {
                write_string(&mut out, name);
            }
            write_string(&mut out, value);
            if insert {
                self.table.insert(name, value);
            }
        }
        out
    }
}

pub(crate) struct Decoder {
    table: Table,
    max_capacity: usize,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::with_max_capacity(INITIAL_TABLE_SIZE)
    }
}

impl Decoder {
    pub(crate) fn with_max_capacity(max_capacity: usize) -> Self {
        Self { table: Table::default(), max_capacity }
    }

    /// Decode one complete block. A list-limit error leaves the table ready
    /// for the next stream; malformed compression invalidates the connection.
    pub(crate) fn decode(
        &mut self,
        mut input: &[u8],
        max_bytes: usize,
        max_fields: usize,
    ) -> Result<Vec<Field>, NetError> {
        let mut fields = Vec::new();
        let mut room = max_bytes;
        let mut oversized = false;
        // The smallest capacity since the previous block, then the final
        // capacity (§4.2). Both precede all field representations.
        for update in 0..2 {
            if !input.first().is_some_and(|tag| tag & 0xe0 == 0x20) {
                break;
            }
            let capacity = read_int(&mut input, 5)?;
            if capacity > self.max_capacity || (update == 1 && capacity < self.table.capacity) {
                return Err(NetError::InvalidHttp("invalid HPACK table size update"));
            }
            self.table.resize(capacity);
        }
        while let Some(&tag) = input.first() {
            if tag & 0xe0 == 0x20 {
                return Err(NetError::InvalidHttp("misplaced HPACK table size update"));
            }
            if fields.len() == max_fields || oversized {
                room = 0;
            }
            let field = if tag & 0x80 != 0 {
                let (name, value) = self.table.get(read_int(&mut input, 7)?)?;
                (field_size(name, value) <= room).then(|| (name.to_vec(), value.to_vec()))
            } else {
                self.literal(&mut input, tag, room)?
            };
            if let Some((name, value)) = field {
                let size = field_size(&name, &value);
                if size <= room {
                    room -= size;
                    fields.push((name, value));
                    continue;
                }
            }
            oversized = true;
        }
        if oversized {
            Err(NetError::HeadersTooLarge)
        } else {
            Ok(fields)
        }
    }

    fn literal(
        &mut self,
        input: &mut &[u8],
        tag: u8,
        room: usize,
    ) -> Result<Option<Field>, NetError> {
        let insert = tag & 0x40 != 0;
        let retain = if insert {
            room.max(self.table.capacity)
        } else {
            room
        };
        let limit = retain.saturating_sub(FIELD_OVERHEAD);
        let index = read_int(input, if insert { 6 } else { 4 })?;
        let name = if index == 0 {
            read_string(input, limit)?
        } else {
            let (name, _) = self.table.get(index)?;
            (name.len() <= limit).then(|| name.to_vec())
        };
        let value_limit = name.as_ref().map_or(0, |name| limit - name.len());
        let field = name.zip(read_string(input, value_limit)?);
        if insert {
            if let Some((name, value)) = &field {
                self.table.insert(name, value);
            } else {
                // A field larger than the maximum table size empties it (§4.4).
                self.table.evict_to(0);
            }
        }
        Ok(field)
    }
}
