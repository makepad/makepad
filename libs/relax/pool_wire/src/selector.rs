//! The 192-byte `MKPJIT02` selector: the one mutable key of the pool. It names the current
//! generation's index root and, while still advertised, the previous one.
//!
//! ```text
//! [0, 8)     magic "MKPJIT02"
//! [8, 12)    version: u32 = 2
//! [12, 16)   flags: u32 = 0 (every bit reserved)
//! [16, 80)   current:  GenTuple
//! [80, 144)  previous: GenTuple (all zero: absent)
//! [144, 188) reserved, zero
//! [188, 192) IEEE CRC-32 of [0, 188)
//! GenTuple = generation: u64, index_id: [u8; 16], root_len: u64, root_sha256: [u8; 32]
//! ```

use crate::codec::{crc32_ieee, SliceWriter, WireError, WireReader, WireWriter};
use crate::types::{Digest32, FileId16, MAGIC_SELECTOR};

pub const SELECTOR_LEN: usize = 192;
pub const SELECTOR_VERSION: u32 = 2;
const CRC_AT: usize = 188;
const RESERVED_LEN: usize = CRC_AT - 144;

/// One generation's root: its index file and that file's length and digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct GenTuple {
    pub generation: u64,
    pub index_id: FileId16,
    pub root_len: u64,
    pub root_sha256: Digest32,
}

impl GenTuple {
    pub const LEN: usize = 64;
    pub const ZERO: GenTuple = GenTuple { generation: 0, index_id: FileId16::ZERO, root_len: 0, root_sha256: Digest32::ZERO };

    pub fn is_zero(&self) -> bool {
        *self == GenTuple::ZERO
    }

    fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put_u64(self.generation)?;
        w.put(&self.index_id.0)?;
        w.put_u64(self.root_len)?;
        w.put(&self.root_sha256.0)
    }

    fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(GenTuple { generation: r.u64()?, index_id: FileId16(r.array()?), root_len: r.u64()?, root_sha256: Digest32(r.array()?) })
    }

    /// A present tuple: a nonzero generation, index identity and root length.
    fn validate(&self, field: &'static str) -> Result<(), WireError> {
        if self.generation == 0 || self.index_id.is_zero() || self.root_len == 0 {
            return Err(WireError::Invalid { field });
        }
        Ok(())
    }
}

/// A decoded, valid selector. `previous` is the generation the selector still advertises as a
/// fallback; its closure stays reachable until a later selector stops naming it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SelectorV2 {
    pub current: GenTuple,
    pub previous: Option<GenTuple>,
}

impl SelectorV2 {
    /// A selector, checked ([`SelectorV2::validate`]).
    pub fn new(current: GenTuple, previous: Option<GenTuple>) -> Result<Self, WireError> {
        let s = SelectorV2 { current, previous };
        s.validate()?;
        Ok(s)
    }

    /// A present current tuple and, if any, a present previous tuple that is strictly older and
    /// names another index.
    pub fn validate(&self) -> Result<(), WireError> {
        self.current.validate("current generation")?;
        if let Some(p) = &self.previous {
            p.validate("previous generation")?;
            if p.generation >= self.current.generation {
                return Err(WireError::Stale { current: p.generation, proposed: self.current.generation });
            }
            if p.index_id == self.current.index_id {
                return Err(WireError::Invalid { field: "previous index" });
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<[u8; SELECTOR_LEN], WireError> {
        self.validate()?;
        let mut out = [0u8; SELECTOR_LEN];
        let mut w = SliceWriter::new(&mut out);
        w.put(&MAGIC_SELECTOR)?;
        w.put_u32(SELECTOR_VERSION)?;
        w.put_u32(0)?;
        self.current.encode(&mut w)?;
        self.previous.unwrap_or(GenTuple::ZERO).encode(&mut w)?;
        w.put_zeros(RESERVED_LEN)?;
        let crc = crc32_ieee(w.written());
        w.put_u32(crc)?;
        w.finish()?;
        Ok(out)
    }

    /// The selector in `bytes`, which must be exactly one valid selector.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < SELECTOR_LEN {
            return Err(WireError::Truncated { at: bytes.len(), need: SELECTOR_LEN - bytes.len() });
        }
        if bytes.len() > SELECTOR_LEN {
            return Err(WireError::Trailing { at: SELECTOR_LEN, left: bytes.len() - SELECTOR_LEN });
        }
        let mut r = WireReader::new(bytes);
        let magic: [u8; 8] = r.array()?;
        if magic != MAGIC_SELECTOR {
            return Err(WireError::BadMagic { found: magic });
        }
        let version = r.u32()?;
        if version != SELECTOR_VERSION {
            return Err(WireError::BadVersion { found: version });
        }
        if r.u32()? != 0 {
            return Err(WireError::Reserved { field: "selector flags" });
        }
        let current = GenTuple::decode(&mut r)?;
        let previous = GenTuple::decode(&mut r)?;
        r.zeros(RESERVED_LEN, "selector reserved bytes")?;
        let stored = r.u32()?;
        r.finish()?;
        let computed = crc32_ieee(&bytes[..CRC_AT]);
        if stored != computed {
            return Err(WireError::BadChecksum { stored, computed });
        }
        SelectorV2::new(current, (!previous.is_zero()).then_some(previous))
    }

    /// The selector that makes `next` current and keeps this one's current as the fallback.
    pub fn advance(&self, next: GenTuple) -> Result<SelectorV2, WireError> {
        let s = SelectorV2::new(next, Some(self.current))?;
        SelectorV2::validate_advance(Some(self), &s)?;
        Ok(s)
    }

    /// Whether `next` may replace `prev` (None: no selector, a cold store). The current generation
    /// strictly increases and names an index neither of `prev`'s tuples names (index files are
    /// immutable and never reused), and `next` advertises as previous nothing but `prev`'s current:
    /// a writer that read an older selector cannot roll the store back or resurrect a retired
    /// root. Publishing the selector already in place is not an advance (the publisher reports it
    /// unchanged).
    pub fn validate_advance(prev: Option<&SelectorV2>, next: &SelectorV2) -> Result<(), WireError> {
        next.validate()?;
        let Some(prev) = prev else {
            return match next.previous {
                None => Ok(()),
                Some(_) => Err(WireError::Invalid { field: "previous generation" }),
            };
        };
        if next.current.generation <= prev.current.generation {
            return Err(WireError::Stale { current: prev.current.generation, proposed: next.current.generation });
        }
        if next.current.index_id == prev.current.index_id || prev.previous.is_some_and(|p| p.index_id == next.current.index_id) {
            return Err(WireError::Invalid { field: "current index" });
        }
        match next.previous {
            None => Ok(()),
            Some(p) if p == prev.current => Ok(()),
            Some(_) => Err(WireError::Invalid { field: "previous generation" }),
        }
    }
}
