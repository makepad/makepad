//! Fixed little-endian primitives with checked arithmetic, and IEEE CRC-32.
//!
//! Every count, offset, length and alignment a decoder reads goes through a checked step here, so
//! corrupt or hostile bytes give a [`WireError`], never a panic, a wrapped value or a read past the
//! input.

use core::fmt;

/// Why bytes were refused. Every decoder in this crate returns one for malformed input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    /// The input ends `need` bytes short of a field that starts at `at`.
    Truncated { at: usize, need: usize },
    /// `left` bytes follow the end of a value that must fill its input exactly.
    Trailing { at: usize, left: usize },
    /// The output has no room for `need` more bytes at `at`.
    NoRoom { at: usize, need: usize },
    /// The file or record does not start with the magic its reader expects.
    BadMagic { found: [u8; 8] },
    /// A version or schema this build does not read.
    BadVersion { found: u32 },
    /// An authenticated block differs from the digest in its launch manifest.
    CorruptBlock,
    /// The stored checksum does not match the bytes.
    BadChecksum { stored: u32, computed: u32 },
    /// A reserved flag bit or reserved byte is set.
    Reserved { field: &'static str },
    /// An arithmetic step (sum, product, alignment, narrowing) does not fit.
    Overflow { field: &'static str },
    /// A range does not lie inside its container.
    OutOfBounds { field: &'static str },
    /// Two ranges that must be disjoint overlap; the indexes of the two rows.
    Overlap { first: u64, second: u64 },
    /// A value is not a multiple of the alignment its field requires.
    Misaligned { field: &'static str },
    /// A tag value the schema does not define.
    UnknownTag { field: &'static str, tag: u64 },
    /// A value breaks a rule of its field (a zero generation, a partial tuple, ...).
    Invalid { field: &'static str },
    /// Required feature bits this reader does not implement.
    UnknownFeatures { bits: u64 },
    /// A writer proposes a generation that does not advance the one it replaces.
    Stale { current: u64, proposed: u64 },
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            WireError::Truncated { at, need } => write!(f, "truncated: {need} more bytes needed at {at}"),
            WireError::Trailing { at, left } => write!(f, "{left} trailing bytes at {at}"),
            WireError::NoRoom { at, need } => write!(f, "no room for {need} bytes at {at}"),
            WireError::BadMagic { found } => write!(f, "bad magic {found:02x?}"),
            WireError::BadVersion { found } => write!(f, "unsupported version {found}"),
            WireError::CorruptBlock => write!(f, "corrupt image block"),
            WireError::BadChecksum { stored, computed } => write!(f, "checksum {stored:08x}, bytes give {computed:08x}"),
            WireError::Reserved { field } => write!(f, "reserved bits set in {field}"),
            WireError::Overflow { field } => write!(f, "{field} overflows"),
            WireError::OutOfBounds { field } => write!(f, "{field} out of bounds"),
            WireError::Overlap { first, second } => write!(f, "rows {first} and {second} overlap"),
            WireError::Misaligned { field } => write!(f, "{field} misaligned"),
            WireError::UnknownTag { field, tag } => write!(f, "unknown {field} tag {tag}"),
            WireError::Invalid { field } => write!(f, "invalid {field}"),
            WireError::UnknownFeatures { bits } => write!(f, "unknown required features {bits:#x}"),
            WireError::Stale { current, proposed } => write!(f, "generation {proposed} does not advance {current}"),
        }
    }
}

/// A forward reader over a byte slice. Each read either takes exactly its bytes or fails with
/// [`WireError::Truncated`] and leaves the position where it was.
#[derive(Clone, Debug)]
pub struct WireReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> WireReader<'a> {
    pub const fn new(bytes: &'a [u8]) -> Self {
        WireReader { bytes, pos: 0 }
    }

    pub const fn position(&self) -> usize {
        self.pos
    }

    pub const fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    #[inline]
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        let short = WireError::Truncated { at: self.pos, need: n };
        let end = self.pos.checked_add(n).ok_or(short)?;
        let out = self.bytes.get(self.pos..end).ok_or(short)?;
        self.pos = end;
        Ok(out)
    }

    #[inline]
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        let bytes = self.bytes.get(self.pos..).and_then(|b| b.first_chunk::<N>())
            .ok_or(WireError::Truncated { at: self.pos, need: N })?;
        self.pos += N;
        Ok(*bytes)
    }

    #[inline]
    pub fn u8(&mut self) -> Result<u8, WireError> {
        let &b = self.bytes.get(self.pos).ok_or(WireError::Truncated { at: self.pos, need: 1 })?;
        self.pos += 1;
        Ok(b)
    }

    #[inline]
    pub fn u16(&mut self) -> Result<u16, WireError> {
        self.array().map(u16::from_le_bytes)
    }

    #[inline]
    pub fn u32(&mut self) -> Result<u32, WireError> {
        self.array().map(u32::from_le_bytes)
    }

    #[inline]
    pub fn u64(&mut self) -> Result<u64, WireError> {
        self.array().map(u64::from_le_bytes)
    }

    #[inline]
    pub fn i64(&mut self) -> Result<i64, WireError> {
        self.array().map(i64::from_le_bytes)
    }

    /// `n` reserved bytes, all of which must be zero.
    pub fn zeros(&mut self, n: usize, field: &'static str) -> Result<(), WireError> {
        let at = self.pos;
        let bytes = self.take(n)?;
        if bytes.iter().any(|&b| b != 0) {
            self.pos = at;
            return Err(WireError::Reserved { field });
        }
        Ok(())
    }

    /// The end of a value that must fill its input exactly.
    pub fn finish(self) -> Result<(), WireError> {
        match self.remaining() {
            0 => Ok(()),
            left => Err(WireError::Trailing { at: self.pos, left }),
        }
    }
}

/// A little-endian byte sink. Implementations refuse a write they have no room for as a whole.
pub trait WireWriter {
    fn put(&mut self, bytes: &[u8]) -> Result<(), WireError>;

    fn put_u8(&mut self, v: u8) -> Result<(), WireError> {
        self.put(&[v])
    }

    fn put_u16(&mut self, v: u16) -> Result<(), WireError> {
        self.put(&v.to_le_bytes())
    }

    fn put_u32(&mut self, v: u32) -> Result<(), WireError> {
        self.put(&v.to_le_bytes())
    }

    fn put_u64(&mut self, v: u64) -> Result<(), WireError> {
        self.put(&v.to_le_bytes())
    }

    fn put_i64(&mut self, v: i64) -> Result<(), WireError> {
        self.put(&v.to_le_bytes())
    }

    fn put_zeros(&mut self, n: usize) -> Result<(), WireError> {
        const Z: [u8; 64] = [0; 64];
        let mut left = n;
        while left > 0 {
            let k = left.min(Z.len());
            self.put(&Z[..k])?;
            left -= k;
        }
        Ok(())
    }
}

/// A writer into a caller's buffer (no allocator).
#[derive(Debug)]
pub struct SliceWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> SliceWriter<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        SliceWriter { buf, pos: 0 }
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    /// The bytes written so far.
    pub fn written(&self) -> &[u8] {
        &self.buf[..self.pos]
    }

    /// The end of a value that must fill its buffer exactly.
    pub fn finish(self) -> Result<(), WireError> {
        match self.buf.len() - self.pos {
            0 => Ok(()),
            left => Err(WireError::Trailing { at: self.pos, left }),
        }
    }
}

impl WireWriter for SliceWriter<'_> {
    #[inline]
    fn put(&mut self, bytes: &[u8]) -> Result<(), WireError> {
        let room = WireError::NoRoom { at: self.pos, need: bytes.len() };
        let end = self.pos.checked_add(bytes.len()).ok_or(room)?;
        self.buf.get_mut(self.pos..end).ok_or(room)?.copy_from_slice(bytes);
        self.pos = end;
        Ok(())
    }
}

#[cfg(any(test, feature = "alloc"))]
impl WireWriter for alloc::vec::Vec<u8> {
    #[inline]
    fn put(&mut self, bytes: &[u8]) -> Result<(), WireError> {
        self.try_reserve(bytes.len()).map_err(|_| WireError::NoRoom { at: self.len(), need: bytes.len() })?;
        self.extend_from_slice(bytes);
        Ok(())
    }
}

/// `offset + len`, which must not exceed `limit`: the range's end.
pub fn checked_range(offset: u64, len: u64, limit: u64, field: &'static str) -> Result<u64, WireError> {
    let end = offset.checked_add(len).ok_or(WireError::Overflow { field })?;
    if end > limit {
        return Err(WireError::OutOfBounds { field });
    }
    Ok(end)
}

/// `count * size` without wrapping.
pub fn checked_mul(count: u64, size: u64, field: &'static str) -> Result<u64, WireError> {
    count.checked_mul(size).ok_or(WireError::Overflow { field })
}

/// `value` rounded up to `align`, a nonzero power of two.
pub fn align_up(value: u64, align: u64, field: &'static str) -> Result<u64, WireError> {
    if !align.is_power_of_two() {
        return Err(WireError::Invalid { field });
    }
    value.checked_add(align - 1).map(|v| v & !(align - 1)).ok_or(WireError::Overflow { field })
}

/// A wire length or offset as a host index.
pub fn to_usize(v: u64, field: &'static str) -> Result<usize, WireError> {
    usize::try_from(v).map_err(|_| WireError::Overflow { field })
}

// Slice n accounts for one byte followed by n zero bytes. Eight
// independent lookups avoid a serial recurrence across a diagnostic tail.
const CRC32_TABLE: [[u32; 256]; 8] = {
    let mut table = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        table[0][i] = c;
        i += 1;
    }
    let mut n = 1;
    while n < 8 {
        i = 0;
        while i < 256 {
            let prev = table[n - 1][i];
            table[n][i] = table[0][prev as u8 as usize] ^ (prev >> 8);
            i += 1;
        }
        n += 1;
    }
    table
};

/// IEEE 802.3 CRC-32 (reflected, polynomial 0xEDB88320), as zlib and MakepadOS's ABI compute it.
pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    crc32_ieee_update(0, bytes)
}

/// Continues `crc` (a finished CRC-32 of the bytes before) over `bytes`.
pub fn crc32_ieee_update(crc: u32, bytes: &[u8]) -> u32 {
    let mut c = !crc;
    let table = &CRC32_TABLE;
    let (words, tail) = bytes.as_chunks::<8>();
    for &[a, b, d, e, f, g, h, i] in words {
        let x = (c ^ u32::from_le_bytes([a, b, d, e])).to_le_bytes();
        c = table[7][x[0] as usize] ^ table[6][x[1] as usize] ^ table[5][x[2] as usize] ^ table[4][x[3] as usize]
            ^ table[3][f as usize] ^ table[2][g as usize] ^ table[1][h as usize] ^ table[0][i as usize];
    }
    for &b in tail {
        c = table[0][(c as u8 ^ b) as usize] ^ (c >> 8);
    }
    !c
}
