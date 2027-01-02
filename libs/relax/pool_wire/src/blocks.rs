//! Block tables: one logical byte stream stored as independently decodable blocks behind an
//! offset table, so a reader authenticates and decodes one block at a time. Schema-4 image
//! sections that are compressed use this form ([`crate::image`]).
//!
//! ```text
//! head    raw_len: u64 | block_raw: u32 | block_count: u32
//! ends    block_count x u64: each block's stored end, counted from the first block
//! blocks  stored bytes back to back
//! ```
//!
//! Block `i` decodes to `min(block_raw, raw_len - i * block_raw)` bytes. A block stored shorter
//! than that is one LZ4 block; one stored at exactly that length is the raw bytes (a writer
//! stores LZ4 only when it is shorter). A longer block, an empty one, or a count that does not
//! cover `raw_len` exactly is refused before any block is read.

use crate::codec::{checked_mul, checked_range, WireError, WireReader, WireWriter};
#[cfg(any(test, feature = "alloc"))]
use crate::codec::to_usize;
use crate::frame::{lz4_decode, LZ4_MAX_EXPANSION};
use crate::index::require;
use core::ops::Range;

/// The fixed head before the offset table.
pub const HEAD_LEN: usize = 16;
/// The block size of byte streams (plans, proofs, names).
pub const STREAM_BLOCK: u32 = 64 << 10;

/// The head of a block table: how much it decodes to and how it is cut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockHead {
    pub raw_len: u64,
    pub block_raw: u32,
    pub block_count: u32,
}

impl BlockHead {
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut r = WireReader::new(bytes.get(..HEAD_LEN).ok_or(WireError::Truncated { at: bytes.len(), need: HEAD_LEN })?);
        let head = Self { raw_len: r.u64()?, block_raw: r.u32()?, block_count: r.u32()? };
        head.validate()?;
        Ok(head)
    }

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        self.validate()?;
        w.put_u64(self.raw_len)?;
        w.put_u32(self.block_raw)?;
        w.put_u32(self.block_count)
    }

    /// A nonzero block size whose blocks cover the stream exactly.
    pub fn validate(&self) -> Result<(), WireError> {
        require(self.block_raw > 0, "block size")?;
        require(self.raw_len.div_ceil(u64::from(self.block_raw)) == u64::from(self.block_count), "block count")
    }

    /// The head and the offset table.
    pub fn table_len(&self) -> Result<u64, WireError> {
        checked_range(HEAD_LEN as u64, checked_mul(u64::from(self.block_count), 8, "block table")?, u64::MAX, "block table")
    }

    /// The decoded length of the longest block: room for any one block, stored or decoded.
    pub fn largest(&self) -> u64 {
        self.raw_len.min(u64::from(self.block_raw))
    }

    /// The decoded length of block `i`.
    pub fn raw_of(&self, i: u32) -> Result<u64, WireError> {
        require(i < self.block_count, "block index")?;
        let start = u64::from(i) * u64::from(self.block_raw);
        Ok((self.raw_len - start).min(u64::from(self.block_raw)))
    }
}

/// A checked block table: the head and every block's stored range. Opening it reads only the
/// head and the offset table.
#[derive(Clone, Copy, Debug)]
pub struct BlockTable<'a> {
    pub head: BlockHead,
    ends: &'a [u8],
}

impl<'a> BlockTable<'a> {
    /// `table`: the head and offset table at the start of a section of `section_len` stored
    /// bytes. Every block is nonempty, no longer than its decoded length, and they tile the
    /// section's rest exactly.
    pub fn open(table: &'a [u8], section_len: u64) -> Result<Self, WireError> {
        let head = BlockHead::decode(table)?;
        let table_len = head.table_len()?;
        require(table.len() as u64 == table_len, "block table length")?;
        let t = Self { head, ends: &table[HEAD_LEN..] };
        let data = section_len.checked_sub(table_len).ok_or(WireError::OutOfBounds { field: "block table" })?;
        let mut prev = 0;
        for i in 0..head.block_count {
            let end = t.end(i);
            let stored = end.checked_sub(prev).ok_or(WireError::Invalid { field: "block order" })?;
            let raw = head.raw_of(i)?;
            require(stored > 0 && stored <= raw && raw <= stored.saturating_mul(LZ4_MAX_EXPANSION), "block length")?;
            prev = end;
        }
        require(prev == data, "unclaimed block bytes")?;
        Ok(t)
    }

    fn end(&self, i: u32) -> u64 {
        let at = i as usize * 8;
        u64::from_le_bytes(self.ends[at..at + 8].try_into().unwrap())
    }

    /// Block `i`'s stored bytes, relative to the start of the section.
    pub fn stored_range(&self, i: u32) -> Result<Range<u64>, WireError> {
        require(i < self.head.block_count, "block index")?;
        let base = self.head.table_len()?;
        let start = if i == 0 { 0 } else { self.end(i - 1) };
        Ok(base + start..base + self.end(i))
    }

    /// The blocks a decoded span `[off, off + len)` touches. Empty for an empty span.
    pub fn blocks_of(&self, off: u64, len: u64) -> Result<Range<u32>, WireError> {
        let end = checked_range(off, len, self.head.raw_len, "block span")?;
        if len == 0 { return Ok(0..0); }
        let size = u64::from(self.head.block_raw);
        Ok((off / size) as u32..end.div_ceil(size) as u32)
    }

    /// Decodes block `i` from its stored bytes into exactly its decoded length.
    pub fn decode_block(&self, i: u32, stored: &[u8], out: &mut [u8]) -> Result<(), WireError> {
        decode_block(&self.head, i, stored, out)
    }
}

/// Decodes block `i` of a table with `head` from its stored bytes. `out` is the block's decoded
/// length.
pub fn decode_block(head: &BlockHead, i: u32, stored: &[u8], out: &mut [u8]) -> Result<(), WireError> {
    let raw = head.raw_of(i)?;
    require(out.len() as u64 == raw && !stored.is_empty() && stored.len() as u64 <= raw, "block length")?;
    if stored.len() == out.len() {
        out.copy_from_slice(stored);
        Ok(())
    } else {
        lz4_decode(stored, &[], out)
    }
}

/// Encodes `raw` as a block table of `block_raw`-byte blocks. Returns the bytes and each block's
/// stored range in them (for per-block digests).
#[cfg(any(test, feature = "alloc"))]
pub fn encode_blocks(raw: &[u8], block_raw: u32) -> Result<(alloc::vec::Vec<u8>, alloc::vec::Vec<Range<usize>>), WireError> {
    encode_blocks_with(raw, block_raw, false)
}

/// [`encode_blocks`], with `optimal` compressed by [`crate::frame::Lz4Optimal`].
#[cfg(any(test, feature = "alloc"))]
pub fn encode_blocks_with(raw: &[u8], block_raw: u32, optimal: bool) -> Result<(alloc::vec::Vec<u8>, alloc::vec::Vec<Range<usize>>), WireError> {
    use alloc::vec::Vec;
    require(block_raw > 0, "block size")?;
    let count = u32::try_from(raw.len().div_ceil(block_raw as usize)).map_err(|_| WireError::Overflow { field: "block count" })?;
    let head = BlockHead { raw_len: raw.len() as u64, block_raw, block_count: count };
    let mut blocks: Vec<u8> = Vec::new();
    let mut ends = Vec::new();
    let mut scratch: Vec<u8> = Vec::new();
    let mut optimal = optimal.then(crate::frame::Lz4Optimal::default);
    for chunk in raw.chunks(block_raw as usize) {
        scratch.clear();
        match &mut optimal {
            Some(encoder) => { encoder.encode(chunk, &[], &mut scratch)?; }
            None => crate::frame::lz4_encode_table(chunk, &mut scratch)?,
        }
        blocks.put(if scratch.len() < chunk.len() { &scratch } else { chunk })?;
        ends.push(blocks.len());
    }
    let table = to_usize(head.table_len()?, "block table")?;
    let mut out = Vec::new();
    out.try_reserve_exact(table + blocks.len()).map_err(|_| WireError::NoRoom { at: 0, need: table + blocks.len() })?;
    head.encode(&mut out)?;
    let mut ranges = Vec::new();
    let mut start = 0;
    for &end in &ends {
        out.put_u64(end as u64)?;
        ranges.push(table + start..table + end);
        start = end;
    }
    out.put(&blocks)?;
    Ok((out, ranges))
}

/// Decodes a whole block table (tests and writers).
#[cfg(any(test, feature = "alloc"))]
pub fn decode_blocks(section: &[u8]) -> Result<alloc::vec::Vec<u8>, WireError> {
    let head = BlockHead::decode(section)?;
    let table = BlockTable::open(section.get(..to_usize(head.table_len()?, "block table")?).ok_or(WireError::Truncated { at: 0, need: HEAD_LEN })?,
        section.len() as u64)?;
    let mut out = alloc::vec![0; to_usize(head.raw_len, "block stream")?];
    for i in 0..head.block_count {
        let r = table.stored_range(i)?;
        let at = u64::from(i) * u64::from(head.block_raw);
        let raw = table.head.raw_of(i)?;
        table.decode_block(i, &section[r.start as usize..r.end as usize], &mut out[at as usize..(at + raw) as usize])?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn stream(n: usize) -> Vec<u8> {
        (0..n).map(|i| if i % 7000 < 3500 { (i % 13) as u8 } else { (i.wrapping_mul(2654435761) >> 13) as u8 }).collect()
    }

    #[test]
    fn block_tables_round_trip_in_any_size_and_refuse_damaged_framing() {
        for (len, block) in [(0, STREAM_BLOCK), (1, STREAM_BLOCK), (STREAM_BLOCK as usize, STREAM_BLOCK), (3 * STREAM_BLOCK as usize + 17, STREAM_BLOCK),
            (1000, 68), (1024 * 68 * 2 + 68 * 5, 1024 * 68)] {
            let raw = stream(len);
            let (bytes, ranges) = encode_blocks(&raw, block).unwrap();
            assert_eq!(decode_blocks(&bytes).unwrap(), raw, "{len} by {block}");
            let head = BlockHead::decode(&bytes).unwrap();
            assert_eq!(head.block_count as usize, ranges.len());
            let table = BlockTable::open(&bytes[..head.table_len().unwrap() as usize], bytes.len() as u64).unwrap();
            for (i, r) in ranges.iter().enumerate() {
                let s = table.stored_range(i as u32).unwrap();
                assert_eq!((s.start as usize, s.end as usize), (r.start, r.end));
            }
            if len > 0 {
                assert_eq!(table.blocks_of(0, 1).unwrap(), 0..1);
                assert_eq!(table.blocks_of(len as u64 - 1, 1).unwrap(), head.block_count - 1..head.block_count);
                assert!(table.blocks_of(len as u64, 1).is_err());
            }
            let table_len = head.table_len().unwrap() as usize;
            // A damaged head or offset is refused by its framing, by the block size its reader
            // expects (a short stream fits in blocks of any size), or at the latest by decoding.
            for at in 0..table_len {
                let mut bad = bytes.clone();
                bad[at] ^= 1;
                let refused = BlockHead::decode(&bad).map_or(true, |h| h.block_raw != block)
                    || BlockTable::open(&bad[..table_len], bad.len() as u64).is_err()
                    || decode_blocks(&bad).map_or(true, |d| d != raw);
                assert!(refused, "{len} by {block}: byte {at}");
            }
            assert!(BlockTable::open(&bytes[..table_len], bytes.len() as u64 + 1).is_err());
        }
        // A count that does not cover the stream, and a zero block size.
        let mut w = Vec::new();
        for head in [BlockHead { raw_len: 10, block_raw: 4, block_count: 2 }, BlockHead { raw_len: 0, block_raw: 0, block_count: 0 }] {
            assert!(head.encode(&mut w).is_err());
        }
    }

    #[test]
    fn a_block_decodes_raw_at_its_length_and_lz4_below_it() {
        let raw = [7u8; 300];
        let (bytes, ranges) = encode_blocks(&raw, 300).unwrap();
        assert!(ranges[0].len() < 300, "repeats compress");
        let head = BlockHead::decode(&bytes).unwrap();
        let mut out = [0; 300];
        decode_block(&head, 0, &raw, &mut out).unwrap();
        assert_eq!(out, raw);
        let mut longer = raw.to_vec();
        longer.push(0);
        assert!(decode_block(&head, 0, &longer, &mut out).is_err());
        assert!(decode_block(&head, 0, &[], &mut out).is_err());
        assert!(decode_block(&head, 1, &raw, &mut out).is_err());
        assert!(decode_block(&head, 0, &bytes[ranges[0].clone()], &mut out[..299]).is_err());
    }
}

#[cfg(any(test, feature = "alloc"))]
pub use verified::VerifiedBlocks;

#[cfg(any(test, feature = "alloc"))]
mod verified {
    use super::*;
    use crate::{Digest32, MappedBytes, fast::{FastRows, FastTarget}, frame::Sha256, image};
    use alloc::{boxed::Box, sync::Arc, vec::Vec};
    use core::sync::atomic::{AtomicU64, Ordering};

    enum Source<'a> {
        Borrowed(&'a [u8]),
        Mapped(Arc<dyn MappedBytes>, Range<usize>),
    }

    /// The mapping, trusted digests and verification bits always travel together.
    /// No section byte (even the block table) is accessed during construction.
    pub struct VerifiedBlocks<'a> {
        data: Source<'a>,
        hashes: Box<[Digest32]>,
        block_raw: Option<u32>,
        verified: Box<[AtomicU64]>,
    }

    impl<'a> VerifiedBlocks<'a> {
        pub fn new(data: &'a [u8], hashes: FastRows<'_, Digest32>, block_raw: Option<u32>) -> Result<Self, WireError> {
            Self::build(Source::Borrowed(data), data.len(), hashes, block_raw)
        }

        pub fn mapped(map: Arc<dyn MappedBytes>, range: Range<usize>, hashes: FastRows<'_, Digest32>, block_raw: Option<u32>)
            -> Result<VerifiedBlocks<'static>, WireError> {
            require(map.as_ref().as_ref().get(range.clone()).is_some(), "mapped block range")?;
            let len = range.len();
            VerifiedBlocks::build(Source::Mapped(map, range), len, hashes, block_raw)
        }

        fn build(data: Source<'a>, len: usize, hashes: FastRows<'_, Digest32>, block_raw: Option<u32>) -> Result<Self, WireError> {
            if let Some(size) = block_raw {
                require(size != 0 && !hashes.is_empty() && (hashes.len() - 1) <= len.saturating_sub(HEAD_LEN) / 8, "block digest count")?;
            } else {
                require(hashes.len() == len.div_ceil(STREAM_BLOCK as usize), "chunk digest count")?;
            }
            let verified = (0..hashes.len().div_ceil(64)).map(|_| AtomicU64::new(0)).collect();
            Ok(Self { data, hashes: hashes.iter().collect::<Result<_, _>>()?, block_raw, verified })
        }

        fn bytes(&self) -> &[u8] {
            match &self.data {
                Source::Borrowed(data) => data,
                Source::Mapped(map, range) => &map.as_ref().as_ref()[range.clone()],
            }
        }

        pub fn stored_len(&self) -> usize { self.bytes().len() }

        /// Includes the table digest, when present.
        pub fn verified_count(&self) -> usize {
            self.verified.iter().map(|w| w.load(Ordering::Acquire).count_ones() as usize).sum()
        }

        fn authenticate(&self, index: usize, bytes: &[u8], sha: &dyn Sha256, check: impl FnOnce() -> Result<(), WireError>) -> Result<(), WireError> {
            let hash = self.hashes.get(index).ok_or(WireError::OutOfBounds { field: "block digest" })?;
            let word = &self.verified[index / 64];
            let mask = 1u64 << (index % 64);
            if word.load(Ordering::Acquire) & mask == 0 {
                let actual = sha.sha256(bytes);
                let mut diff = 0u8;
                for (&a, &b) in actual.0.iter().zip(&hash.0) { diff |= a ^ b; }
                if core::hint::black_box(diff) != 0 { return Err(WireError::CorruptBlock); }
                check()?;
                word.fetch_or(mask, Ordering::Release);
            }
            Ok(())
        }

        /// Infer the table extent from the authenticated count, never from untrusted offsets.
        pub fn table(&self, sha: &dyn Sha256) -> Result<BlockTable<'_>, WireError> {
            let size = self.block_raw.ok_or(WireError::Invalid { field: "raw section" })?;
            let bytes = self.bytes();
            let len = HEAD_LEN + (self.hashes.len() - 1) * 8;
            let table = bytes.get(..len).ok_or(WireError::CorruptBlock)?;
            self.authenticate(0, table, sha, || BlockTable::open(table, bytes.len() as u64).map(|_| ()))?;
            let head = BlockHead::decode(table)?;
            require(head.block_raw == size && head.block_count as usize == self.hashes.len() - 1, "image block table")?;
            Ok(BlockTable { head, ends: &table[HEAD_LEN..] })
        }

        pub fn get_block(&self, idx: usize, sha: &dyn Sha256) -> Result<&[u8], WireError> {
            let bytes = self.bytes();
            let (index, range) = if self.block_raw.is_some() {
                let i = u32::try_from(idx).map_err(|_| WireError::Overflow { field: "block index" })?;
                let r = self.table(sha)?.stored_range(i)?;
                (idx + 1, to_usize(r.start, "block")?..to_usize(r.end, "block")?)
            } else {
                require(idx < self.hashes.len(), "chunk index")?;
                let at = idx * STREAM_BLOCK as usize;
                (idx, at..bytes.len().min(at.saturating_add(STREAM_BLOCK as usize)))
            };
            let block = bytes.get(range).ok_or(WireError::CorruptBlock)?;
            self.authenticate(index, block, sha, || Ok(()))?;
            Ok(block)
        }

        /// A raw span, including rows that straddle an authentication boundary.
        pub fn range(&self, range: Range<usize>, sha: &dyn Sha256) -> Result<&[u8], WireError> {
            require(self.block_raw.is_none(), "blocked section")?;
            let bytes = self.bytes().get(range.clone()).ok_or(WireError::OutOfBounds { field: "raw span" })?;
            if !bytes.is_empty() {
                for i in range.start / STREAM_BLOCK as usize..range.end.div_ceil(STREAM_BLOCK as usize) {
                    self.get_block(i, sha)?;
                }
            }
            Ok(bytes)
        }

        pub fn decode(&self, idx: usize, out: &mut [u8], sha: &dyn Sha256) -> Result<(), WireError> {
            let stored = self.get_block(idx, sha)?;
            self.table(sha)?.decode_block(idx as u32, stored, out)
        }

        pub fn read(&self, off: u64, len: u64, sha: &dyn Sha256) -> Result<Vec<u8>, WireError> {
            let table = self.table(sha)?;
            let mut out = Vec::new();
            for i in table.blocks_of(off, len)? {
                let mut buf = alloc::vec![0; table.head.raw_of(i)? as usize];
                self.decode(i as usize, &mut buf, sha)?;
                let start = u64::from(i) * u64::from(table.head.block_raw);
                let lo = off.saturating_sub(start) as usize;
                let hi = (off + len - start).min(buf.len() as u64) as usize;
                out.put(&buf[lo..hi])?;
            }
            Ok(out)
        }

        fn bucket(&self, sym: &Digest32, width: usize, rows: Option<u64>, sha: &dyn Sha256) -> Result<(u32, &[u8]), WireError> {
            self.range(0..4, sha)?;
            let (bits, table, n) = image::lookup_head(self.bytes(), width, rows)?;
            let bucket = image::bucket_of(sym, bits) as usize;
            let at = 4 + 4 * bucket;
            let mut r = WireReader::new(self.range(at..table.min(at + 8), sha)?);
            let start = u64::from(r.u32()?);
            let end = if r.remaining() == 0 { n } else { u64::from(r.u32()?) };
            require(start <= end && end <= n, "lookup bucket")?;
            Ok((bits, self.range(table + start as usize * width..table + end as usize * width, sha)?))
        }

        pub fn slot(&self, sym: &Digest32, total: u32, sha: &dyn Sha256,
            mut sym_of: impl FnMut(u32) -> Result<Digest32, WireError>) -> Result<Option<u32>, WireError> {
            let (bits, rows) = self.bucket(sym, image::SlotLookup::ROW, Some(total.into()), sha)?;
            let fp = image::slot_key(sym, bits).1;
            for row in rows.chunks_exact(image::SlotLookup::ROW) {
                let mut r = WireReader::new(row);
                if r.u32()? != fp { continue; }
                let id = r.u32()?;
                require(id < total, "lookup slot")?;
                if sym_of(id)? == *sym { return Ok(Some(id)); }
            }
            Ok(None)
        }

        pub fn descriptor(&self, sym: &Digest32, sha: &dyn Sha256) -> Result<Option<FastTarget>, WireError> {
            let (_, rows) = self.bucket(sym, image::DescLookup::ROW, None, sha)?;
            for row in rows.chunks_exact(image::DescLookup::ROW) {
                if row[..32] == sym.0 { return Ok(Some(FastTarget::decode(row[32..].try_into().unwrap())?)); }
            }
            Ok(None)
        }
    }
}
