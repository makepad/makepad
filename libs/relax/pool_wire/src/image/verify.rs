//! Checking a schema-4 image against itself and its packs while holding only a few blocks of it.
//!
//! [`verify_image`] reads a page whose sections are already authenticated (each matched its
//! directory digest) through an [`ImageSource`]: FastLaunch, Packs and FastStartupFns whole,
//! a decoded boot plan, a piece of each lookup and one block of data or cold slots at a
//! time. It checks every lazy digest. The alias and object span lists allow validation
//! without retaining any cold rows, data slabs or variable descriptor payloads.
//!
//! [`check_image`] does that over a page in memory, checks every section digest and padding
//! byte, and also expands every certificate and resolves every symbol.

use super::*;
use crate::blocks::{decode_blocks, BlockHead, BlockTable, HEAD_LEN as BLOCK_HEAD};
use crate::fast::{FastBindings, FastTag};
use crate::index::check_cancel;
use crate::{Cancel, WireReader};
use alloc::vec::Vec;

const _: () = assert!(META_ROWS as usize * ColdDigest::LEN % DIGEST_CHUNK == 0);

/// Where a physical slot's function record is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub pack_idx: u32,
    pub frame_id: u32,
    pub raw_off: u32,
    pub raw_len: u64,
}

/// A page being checked and the packs it names.
pub trait ImageSource {
    type Error: From<WireError>;
    /// Fills `out` with the page's bytes at `offset`.
    fn read(&mut self, offset: u64, out: &mut [u8]) -> Result<(), Self::Error>;
    /// A decoded boot plan, metadata block or data block. A rewrite can
    /// retain these bytes for use only after the entire check succeeds.
    fn decoded(&mut self, _section: ImageSection, _index: u32, _bytes: &[u8]) -> Result<(), Self::Error> { Ok(()) }
    /// The page's packs and the head digest FastLaunch gives each, before any record.
    fn packs(&mut self, packs: &[PackEntry], heads: &[Digest32]) -> Result<(), Self::Error>;
    /// A physical slot's function record: `object_id` at `place`.
    fn function(&mut self, slot: u32, place: &Placement, object_id: &Digest32) -> Result<(), Self::Error>;
    /// A shared slot's record at `place`, stored under another identity than `object_id`.
    fn shared(&mut self, _slot: u32, _place: &Placement, _object_id: &Digest32) -> Result<(), Self::Error> { Ok(()) }
    /// A sealed prefix's canonical winners in slot order. The proof table
    /// locates the certificate behind each winner's dependency summary. `meta` is resolved.
    fn startup_winner(&mut self, _slot: u32, _meta: &ColdMeta, _digest: &ColdDigest, _launch: &ImageLaunch<'_>,
        _proofs: &BlockTable<'_>) -> Result<(), Self::Error> { Ok(()) }
    /// A baked object's canonical initializer identity.
    fn data(&mut self, item: &FastDataMap) -> Result<(), Self::Error>;
}

/// What a checked image holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageReport {
    pub launch: LaunchHead,
    pub target_arch: Option<TargetArch>,
    pub total_syms: u32,
    /// Slots whose record is stored under their own identity.
    pub physical: u32,
    pub shared: u32,
    pub aliases: u32,
    pub unselected: u32,
    pub descriptors: u64,
    pub data_items: u64,
    pub startup_fns: u64,
    /// The most scratch the check held at once, in bytes.
    pub peak_scratch: usize,
}

#[derive(Default)]
struct Scratch {
    held: usize,
    peak: usize,
}

impl Scratch {
    /// Reject attacker-controlled capacities before asking the allocator for them.
    fn vec<T>(&mut self, n: usize) -> Result<Vec<T>, WireError> {
        let bytes = n.checked_mul(core::mem::size_of::<T>()).ok_or(WireError::Overflow { field: "image scratch" })?;
        let err = WireError::NoRoom { at: self.held, need: bytes };
        if bytes >= (16 << 20) - self.held { return Err(err); }
        let mut v = Vec::new();
        v.try_reserve_exact(n).map_err(|_| err)?;
        self.held += bytes;
        self.peak = self.peak.max(self.held);
        Ok(v)
    }

    fn release(&mut self, n: usize) { self.held -= n; }

    fn bytes(&mut self, n: usize) -> Result<Vec<u8>, WireError> {
        let mut v = self.vec(n)?;
        v.resize(n, 0);
        Ok(v)
    }
}

fn read_at<S: ImageSource>(src: &mut S, head: &ImageHead, section: ImageSection, at: u64, out: &mut [u8]) -> Result<(), S::Error> {
    let range = head.range(section);
    checked_range(at, out.len() as u64, range.end - range.start, "image read")?;
    src.read(range.start + at, out)
}

fn read_section<S: ImageSource>(src: &mut S, head: &ImageHead, section: ImageSection, sha: &dyn Sha256, scratch: &mut Scratch) -> Result<Vec<u8>, S::Error> {
    let mut bytes = scratch.bytes(crate::to_usize(head.row(section).stored_len, "image section")?)?;
    read_at(src, head, section, 0, &mut bytes)?;
    require(sha.sha256(&bytes) == head.row(section).sha256, "section sha256")?;
    Ok(bytes)
}

/// The expected table size comes from the authenticated launch digest array, never
/// from the untrusted head of the section.
fn read_table<S: ImageSource>(src: &mut S, head: &ImageHead, section: ImageSection, hashes: FastRows<'_, Digest32>,
    sha: &dyn Sha256, scratch: &mut Scratch) -> Result<Vec<u8>, S::Error> {
    let count = hashes.len().checked_sub(1).ok_or(WireError::Invalid { field: "launch block digests" })?;
    let len = checked_range(BLOCK_HEAD as u64, count as u64 * 8, head.row(section).stored_len, "block table")?;
    let mut table = scratch.bytes(crate::to_usize(len, "block table")?)?;
    read_at(src, head, section, 0, &mut table)?;
    require(sha.sha256(&table) == hashes.get(0)?, "image block sha256")?;
    let block = BlockHead::decode(&table)?;
    require(Some(block.block_raw) == section.block_raw() && block.block_count as usize == count, "image block size")?;
    Ok(table)
}

/// Reads and decodes block `i` into `raw` (its decoded length).
fn decode_at<S: ImageSource>(src: &mut S, head: &ImageHead, section: ImageSection, t: &BlockTable<'_>, i: u32,
    stored: &mut [u8], raw: &mut [u8], digest: Digest32, sha: &dyn Sha256) -> Result<usize, S::Error> {
    let r = t.stored_range(i)?;
    let stored = &mut stored[..(r.end - r.start) as usize];
    read_at(src, head, section, r.start, stored)?;
    require(sha.sha256(stored) == digest, "image block sha256")?;
    let n = t.head.raw_of(i)? as usize;
    t.decode_block(i, stored, &mut raw[..n])?;
    src.decoded(section, i, &raw[..n])?;
    Ok(n)
}

/// The table digest, then each stored block's.
fn check_block_digests<S: ImageSource>(src: &mut S, head: &ImageHead, section: ImageSection, table: &[u8], hashes: FastRows<'_, Digest32>,
    sha: &dyn Sha256, scratch: &mut Scratch, cancel: &dyn Cancel) -> Result<(), S::Error> {
    let t = BlockTable::open(table, head.row(section).stored_len)?;
    let mut buf = scratch.bytes(t.head.largest() as usize)?;
    for i in 0..t.head.block_count {
        check_cancel(cancel)?;
        let r = t.stored_range(i)?;
        let stored = &mut buf[..(r.end - r.start) as usize];
        read_at(src, head, section, r.start, stored)?;
        require(sha.sha256(stored) == hashes.get(i as usize + 1)?, "image block sha256")?;
    }
    scratch.release(buf.len());
    Ok(())
}

fn check_chunk_digests<S: ImageSource>(src: &mut S, head: &ImageHead, section: ImageSection, hashes: FastRows<'_, Digest32>, sha: &dyn Sha256,
    scratch: &mut Scratch, cancel: &dyn Cancel) -> Result<(), S::Error> {
    let len = head.row(section).stored_len;
    let mut buf = scratch.bytes(len.min(DIGEST_CHUNK as u64) as usize)?;
    for (i, at) in (0..len).step_by(DIGEST_CHUNK).enumerate() {
        check_cancel(cancel)?;
        let chunk = &mut buf[..(len - at).min(DIGEST_CHUNK as u64) as usize];
        read_at(src, head, section, at, chunk)?;
        if sha.sha256(chunk) != hashes.get(i)? { return Err(WireError::Invalid { field: "image chunk sha256" }.into()); }
    }
    scratch.release(buf.len());
    Ok(())
}

/// An order-independent sum over (slot, lookup key) pairs: equal sums over the slots and over
/// the lookup rows (with each slot in exactly one row) mean every row has its slot's key.
fn key_term(slot: u32, key: (u32, u32), sha: &dyn Sha256) -> u128 {
    let mut bytes = [0; 12];
    bytes[..4].copy_from_slice(&slot.to_le_bytes());
    bytes[4..8].copy_from_slice(&key.0.to_le_bytes());
    bytes[8..].copy_from_slice(&key.1.to_le_bytes());
    u128::from_le_bytes(sha.sha256(&bytes).0[..16].try_into().unwrap())
}

struct Bits(Vec<u64>);

impl Bits {
    fn new(n: u32, scratch: &mut Scratch) -> Result<Self, WireError> {
        let words = (n as usize).div_ceil(64);
        let mut v = scratch.vec(words)?;
        v.resize(words, 0);
        Ok(Self(v))
    }

    fn get(&self, i: u32) -> bool { self.0[i as usize / 64] >> (i % 64) & 1 != 0 }

    /// Sets bit `i`; false if it was set.
    fn set(&mut self, i: u32) -> bool {
        let was = self.get(i);
        self.0[i as usize / 64] |= 1 << (i % 64);
        !was
    }
}

/// Parse the prefix, bucket starts and rows from the same authenticated chunks.
fn lookup<S: ImageSource, const WIDTH: usize>(src: &mut S, head: &ImageHead, section: ImageSection, hashes: FastRows<'_, Digest32>,
    sha: &dyn Sha256, scratch: &mut Scratch, cancel: &dyn Cancel, mut each: impl FnMut(u32, u32, &[u8]) -> Result<(), WireError>)
    -> Result<u64, S::Error> {
    let len = head.row(section).stored_len;
    let mut buf = scratch.bytes(len.min(DIGEST_CHUNK as u64) as usize)?;
    let mut cursor = 0u64;
    let mut read = |mut out: &mut [u8]| -> Result<(), S::Error> {
        checked_range(cursor, out.len() as u64, len, "lookup bytes")?;
        while !out.is_empty() {
            let at = (cursor % DIGEST_CHUNK as u64) as usize;
            if at == 0 {
                check_cancel(cancel)?;
                let chunk = &mut buf[..(len - cursor).min(DIGEST_CHUNK as u64) as usize];
                read_at(src, head, section, cursor, chunk)?;
                let i = (cursor / DIGEST_CHUNK as u64) as usize;
                require(sha.sha256(chunk) == hashes.get(i)?, "image chunk sha256")?;
            }
            let n = out.len().min(buf.len() - at);
            out[..n].copy_from_slice(&buf[at..at + n]);
            cursor += n as u64;
            out = &mut out[n..];
        }
        Ok(())
    };
    let mut word = [0; 4];
    read(&mut word)?;
    let bits = u32::from_le_bytes(word);
    require(bits <= 16, "lookup prefix")?;
    let body = len.checked_sub(4 + (4u64 << bits)).ok_or(WireError::Invalid { field: "lookup rows" })?;
    let rows = body / WIDTH as u64;
    require(body % WIDTH as u64 == 0 && prefix_bits(rows) == bits && rows <= u64::from(u32::MAX), "lookup rows")?;
    let mut starts = scratch.vec(1usize << bits)?;
    for _ in 0..1usize << bits {
        read(&mut word)?;
        let start = u32::from_le_bytes(word);
        require(starts.last().is_none_or(|&prev| prev <= start) && u64::from(start) <= rows, "lookup bucket")?;
        starts.push(start);
    }
    require(starts[0] == 0, "lookup bucket")?;
    let mut row = [0; WIDTH];
    let mut bucket = 0;
    for i in 0..rows {
        read(&mut row)?;
        while bucket + 1 < starts.len() && u64::from(starts[bucket + 1]) <= i { bucket += 1; }
        each(bits, bucket as u32, &row)?;
    }
    scratch.release(buf.len() + starts.len() * 4);
    Ok(rows)
}

struct Boot {
    imports: u32,
    symbols: u32,
    aliases: Vec<(u32, u32, Digest32)>,
    traits: Vec<u8>,
}

fn check_boot<S: ImageSource>(src: &mut S, head: &ImageHead, prefix: u32, sha: &dyn Sha256, scratch: &mut Scratch, cancel: &dyn Cancel)
    -> Result<Boot, S::Error> {
    let stored = read_section(src, head, ImageSection::FastBootPlan, sha, scratch)?;
    let h = BlockHead::decode(&stored)?;
    require(h.block_raw == STREAM_BLOCK && h.table_len()? <= stored.len() as u64, "boot table")?;
    let t = BlockTable::open(&stored[..h.table_len()? as usize], stored.len() as u64)?;
    let mut raw = scratch.bytes(crate::to_usize(h.raw_len, "boot plan")?)?;
    for (i, chunk) in raw.chunks_mut(STREAM_BLOCK as usize).enumerate() {
        check_cancel(cancel)?;
        let r = t.stored_range(i as u32)?;
        t.decode_block(i as u32, &stored[r.start as usize..r.end as usize], chunk)?;
    }
    let boot = FastBootPlan::decode(&raw, head.total_syms())?;
    if prefix != 0 {
        require(boot.startup.is_empty(), "duplicate sealed prefix")?;
        for id in boot.order.iter() { require(id? >= prefix, "duplicate sealed prediction")?; }
    }
    src.decoded(ImageSection::FastBootPlan, 0, &raw)?;
    let mut aliases = scratch.vec(boot.aliases.len())?;
    for alias in boot.aliases.iter() {
        let alias = alias?;
        aliases.push((alias.target, alias.slot_id, Digest32::ZERO));
    }
    let mut traits = scratch.vec(boot.traits.len())?;
    traits.extend_from_slice(boot.traits);
    scratch.release(raw.len() + stored.len());
    Ok(Boot { imports: boot.import_count, symbols: boot.symbol_count, aliases, traits })
}

#[derive(Clone, Copy)]
struct Span {
    slab: u32,
    start: u32,
    end: u64,
}

fn check_map<S: ImageSource>(src: &mut S, head: &ImageHead, data: &DataHead, hashes: FastRows<'_, Digest32>,
    sha: &dyn Sha256, scratch: &mut Scratch, cancel: &dyn Cancel) -> Result<Vec<Span>, S::Error> {
    let section = ImageSection::FastDataMap;
    let len = head.row(section).stored_len;
    let mut spans = scratch.vec(data.data_map_count as usize)?;
    // A row can straddle two authenticated chunks. Carry the trailing bytes to the
    // front of the buffer, so each byte is read once and checked before it is parsed.
    let mut buf = scratch.bytes(len.min(DIGEST_CHUNK as u64) as usize + FastDataMap::LEN)?;
    let mut carry = 0;
    let mut last = Digest32::ZERO;
    for (i, at) in (0..len).step_by(DIGEST_CHUNK).enumerate() {
        check_cancel(cancel)?;
        let end = carry + (len - at).min(DIGEST_CHUNK as u64) as usize;
        read_at(src, head, section, at, &mut buf[carry..end])?;
        require(sha.sha256(&buf[carry..end]) == hashes.get(i)?, "image chunk sha256")?;
        for bytes in buf[..end].chunks_exact(FastDataMap::LEN) {
            let item = FastDataMap::decode(bytes)?;
            require(item.data_id > last, "data map order")?;
            item.validate(data)?;
            last = item.data_id;
            spans.push(Span { slab: item.slab, start: item.offset, end: u64::from(item.offset) + item.size });
            src.data(&item)?;
        }
        carry = end % FastDataMap::LEN;
        buf.copy_within(end - carry..end, 0);
    }
    require(carry == 0 && spans.len() == data.data_map_count as usize, "data map length")?;
    scratch.release(buf.len());
    spans.sort_unstable_by_key(|s| (s.slab, s.start));
    for pair in spans.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        require(a.slab != b.slab || (a.start < b.start && a.end <= u64::from(b.start)), "data overlap")?;
    }
    Ok(spans)
}

fn check_data<S: ImageSource>(src: &mut S, head: &ImageHead, launch: &ImageLaunch<'_>, imports: u32, sha: &dyn Sha256,
    scratch: &mut Scratch, cancel: &dyn Cancel) -> Result<u64, S::Error> {
    let section = ImageSection::FastDataImage;
    let hashes = launch.data_image_hashes;
    let table = read_table(src, head, section, hashes, sha, scratch)?;
    let t = BlockTable::open(&table, head.row(section).stored_len)?;
    require(t.head.raw_len >= DataHead::LEN as u64, "data header")?;
    let mut stored = scratch.bytes(t.head.largest() as usize)?;
    let mut raw = scratch.bytes(t.head.largest() as usize)?;
    decode_at(src, head, section, &t, 0, &mut stored, &mut raw, hashes.get(1)?, sha)?;
    let data = DataHead::decode(&raw[..DataHead::LEN])?;
    data.validate(launch.head.ro_len, launch.head.rw_len, t.head.raw_len, head.row(ImageSection::FastDataMap).stored_len)?;
    let spans = check_map(src, head, &data, launch.data_map_hashes, sha, scratch, cancel)?;
    let contains = |slab: u32, off: u32, width: u64| {
        let i = spans.partition_point(|s| (s.slab, s.start) <= (slab, off));
        i > 0 && spans[i - 1].slab == slab && u64::from(off) + width <= spans[i - 1].end
    };
    // Relocations are ordered by destination. Walk the initialized bytes alongside
    // them to check the original pointer words without holding either complete stream.
    let reloc_off = data.relocs_off()?;
    let size = u64::from(STREAM_BLOCK);
    // The block straddling the slabs and relocation table belongs to
    // both cursors. Keep its slab tail until the placeholder walk arrives.
    let first = (reloc_off / size) as u32;
    let mut tail = scratch.bytes(if first != 0 { (reloc_off % size) as usize } else { 0 })?;
    let mut relocs = scratch.bytes(t.head.largest() as usize)?;
    if first == 0 { relocs.copy_from_slice(&raw); }
    let mut cursor = 0u32;
    let mut zeros = |src: &mut S, stored: &mut [u8], tail: &[u8], start: u64, end: u64| -> Result<(), S::Error> {
        loop {
            let at = size * u64::from(cursor);
            let local = |off: u64| off.saturating_sub(at).min(size) as usize;
            require(raw[local(start)..local(end)].iter().all(|&b| b == 0), "data placeholder")?;
            if at + size >= end { return Ok(()); }
            check_cancel(cancel)?;
            cursor += 1;
            if cursor == first && !tail.is_empty() {
                raw[..tail.len()].copy_from_slice(tail);
            } else {
                decode_at(src, head, section, &t, cursor, stored, &mut raw, hashes.get(cursor as usize + 1)?, sha)?;
            }
        }
    };
    let mut prev_end = None;
    for i in first..t.head.block_count {
        check_cancel(cancel)?;
        let n = if i == 0 { t.head.raw_of(0)? as usize } else {
            decode_at(src, head, section, &t, i, &mut stored, &mut relocs, hashes.get(i as usize + 1)?, sha)?
        };
        if i == first {
            let len = tail.len();
            tail.copy_from_slice(&relocs[..len]);
        }
        let start = reloc_off.saturating_sub(u64::from(i) * size) as usize;
        for bytes in relocs[start..n].chunks_exact(FastDataReloc::LEN) {
            let r = FastDataReloc::decode(bytes)?;
            r.validate(&data, head.total_syms(), imports)?;
            require(prev_end.is_none_or(|end| end <= (r.dst_slab, u64::from(r.dst_off))), "data relocation order")?;
            prev_end = Some((r.dst_slab, u64::from(r.dst_off) + 8));
            require(contains(r.dst_slab, r.dst_off, 8), "data relocation object")?;
            if matches!(r.target_kind, FastDataReloc::RO | FastDataReloc::RW) {
                require(contains(r.target_kind, r.target_idx, 0), "data target object")?;
            }
            let at = DataHead::LEN as u64 + if r.dst_slab == FastDataReloc::RO { 0 } else { data.ro_len } + u64::from(r.dst_off);
            zeros(src, &mut stored, &tail, at, at + 8)?;
        }
    }
    // Consume every remaining data block, including those without a relocation.
    zeros(src, &mut stored, &tail, data.init_end()?, reloc_off)?;
    scratch.release(table.len() + stored.len() + raw.len() + relocs.len() + tail.len() + core::mem::size_of_val(&spans[..]));
    Ok(data.data_map_count.into())
}

struct StartupStream {
    off: u64,
    len: u64,
    stride: usize,
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
    cur: Option<FastStartupFn>,
    consumed: usize,
    count: usize,
    hasher: alloc::boxed::Box<dyn crate::frame::Sha256Hasher>,
}

enum StartupCursor {
    Memory {
        rows: Vec<FastStartupFn>,
        next: usize,
    },
    Streamed(StartupStream),
}

impl StartupCursor {
    fn open<S: ImageSource>(
        src: &mut S, head: &ImageHead, launch: &ImageLaunch<'_>, sha: &dyn Sha256, scratch: &mut Scratch, cancel: &dyn Cancel,
    ) -> Result<Self, S::Error> {
        let len = head.row(ImageSection::FastStartupFns).stored_len;
        require(len % FastStartupFn::LEN as u64 == 0, "startup rows")?;
        let count = crate::to_usize(len / FastStartupFn::LEN as u64, "startup rows")?;
        let stride = (DIGEST_CHUNK / FastStartupFn::LEN) * FastStartupFn::LEN;
        if let Some(mut hasher) = sha.hasher() {
            let mut buf = scratch.bytes(len.min(stride as u64) as usize)?;
            let mut off = 0u64;
            let mut idx = 0usize;
            let mut end = 0u64;
            let mut prev_slot: Option<u32> = None;
            let mut slot_sorted = true;
            let mut exec_sorted = true;
            let mut prefix_ok = true;
            while off < len {
                check_cancel(cancel)?;
                let n = (len - off).min(stride as u64) as usize;
                read_at(src, head, ImageSection::FastStartupFns, off, &mut buf[..n])?;
                hasher.update(&buf[..n]);
                for row_bytes in buf[..n].chunks_exact(FastStartupFn::LEN) {
                    let row = FastStartupFn::decode(row_bytes)?;
                    if row.exec_off < end {
                        exec_sorted = false;
                    } else {
                        end = checked_range(
                            row.exec_off,
                            u64::from(row.code_len) + u64::from(row.unwind_len),
                            launch.head.exec_len,
                            "startup extent",
                        )?;
                    }
                    if prev_slot.is_some_and(|prev| row.slot_id <= prev) {
                        slot_sorted = false;
                    }
                    prev_slot = Some(row.slot_id);
                    if launch.head.startup_slot_count != 0 && row.slot_id as usize != idx {
                        prefix_ok = false;
                    }
                    idx += 1;
                }
                off += n as u64;
            }
            require(hasher.finalize() == head.row(ImageSection::FastStartupFns).sha256, "section sha256")?;
            if slot_sorted && exec_sorted && prefix_ok {
                let pass2_hasher = sha.hasher().ok_or(WireError::Invalid { field: "section sha256" })?;
                return Ok(Self::Streamed(StartupStream {
                    off: 0, len, stride, buf, pos: 0, filled: 0, cur: None, consumed: 0, count, hasher: pass2_hasher,
                }));
            }
            scratch.release(buf.len());
            drop(buf);
        }
        let startup_bytes = read_section(src, head, ImageSection::FastStartupFns, sha, scratch)?;
        let mut startup: Vec<FastStartupFn> = scratch.vec(startup_bytes.len() / FastStartupFn::LEN)?;
        for row in startup_bytes.chunks_exact(FastStartupFn::LEN) { startup.push(FastStartupFn::decode(row)?); }
        scratch.release(startup_bytes.len());
        drop(startup_bytes);
        startup.sort_unstable_by_key(|r| r.exec_off);
        let mut end = 0;
        for row in &startup {
            require(row.exec_off >= end, "startup overlap")?;
            end = checked_range(row.exec_off, u64::from(row.code_len) + u64::from(row.unwind_len), launch.head.exec_len, "startup extent")?;
        }
        startup.sort_unstable_by_key(|r| r.slot_id);
        if launch.head.startup_slot_count != 0 {
            require(startup.iter().enumerate().all(|(i, r)| r.slot_id as usize == i), "startup prefix")?;
        }
        if startup.windows(2).any(|w| w[0].slot_id == w[1].slot_id) {
            return Err(WireError::Invalid { field: "duplicate startup winner" }.into());
        }
        Ok(Self::Memory { rows: startup, next: 0 })
    }

    fn peek<S: ImageSource>(&mut self, src: &mut S, head: &ImageHead, cancel: &dyn Cancel) -> Result<Option<FastStartupFn>, S::Error> {
        match self {
            Self::Memory { rows, next } => Ok(rows.get(*next).copied()),
            Self::Streamed(st) => {
                if st.cur.is_some() {
                    return Ok(st.cur);
                }
                if st.pos == st.filled {
                    if st.off >= st.len {
                        return Ok(None);
                    }
                    check_cancel(cancel)?;
                    let n = (st.len - st.off).min(st.stride as u64) as usize;
                    read_at(src, head, ImageSection::FastStartupFns, st.off, &mut st.buf[..n])?;
                    st.hasher.update(&st.buf[..n]);
                    st.off += n as u64;
                    st.pos = 0;
                    st.filled = n;
                }
                let row = FastStartupFn::decode(&st.buf[st.pos..st.pos + FastStartupFn::LEN])?;
                st.pos += FastStartupFn::LEN;
                st.cur = Some(row);
                Ok(st.cur)
            }
        }
    }

    fn advance(&mut self) {
        match self {
            Self::Memory { next, .. } => *next += 1,
            Self::Streamed(st) => {
                st.cur = None;
                st.consumed += 1;
            }
        }
    }

    fn finish(self, expected_sha: Digest32, scratch: &mut Scratch) -> Result<u64, WireError> {
        match self {
            Self::Memory { rows, next } => {
                if next != rows.len() {
                    return Err(WireError::Invalid { field: "launch slot" });
                }
                let count = rows.len() as u64;
                scratch.release(core::mem::size_of_val(&rows[..]));
                Ok(count)
            }
            Self::Streamed(st) => {
                let buf_len = st.buf.len();
                let ok = st.consumed == st.count && st.cur.is_none() && st.off == st.len && st.pos == st.filled;
                let digest = st.hasher.finalize();
                scratch.release(buf_len);
                if !ok {
                    return Err(WireError::Invalid { field: "launch slot" });
                }
                require(digest == expected_sha, "section sha256")?;
                Ok(st.count as u64)
            }
        }
    }
}

/// Checks the image `head` describes, reading it through `src`.
pub fn verify_image<S: ImageSource>(head: &ImageHead, src: &mut S, sha: &dyn Sha256, cancel: &dyn Cancel) -> Result<ImageReport, S::Error> {
    use ImageSection::*;
    let mut scratch = Scratch::default();
    let total = head.total_syms();
    check_cancel(cancel)?;
    let launch_bytes = read_section(src, head, FastLaunch, sha, &mut scratch)?;
    let launch = ImageLaunch::decode(&launch_bytes)?;
    launch.check(head)?;

    let pack_bytes = read_section(src, head, Packs, sha, &mut scratch)?;
    let mut packs: Vec<PackEntry> = scratch.vec(pack_bytes.len() / PackEntry::LEN)?;
    for row in pack_bytes.chunks_exact(PackEntry::LEN) {
        let pack = PackEntry::decode(&mut WireReader::new(row))?;
        if packs.iter().any(|p| p.pack_id == pack.pack_id) { return Err(WireError::Invalid { field: "duplicate image pack" }.into()); }
        require(pack.pack_flags == 0 || packs.is_empty() && launch.head.startup_slot_count != 0, "startup pack ordinal")?;
        packs.push(pack);
    }
    let sealed = packs.first().is_some_and(|p| p.pack_flags == PackEntry::STARTUP);
    let mut heads: Vec<Digest32> = scratch.vec(packs.len())?;
    for h in launch.pack_heads.iter() { heads.push(h?); }
    src.packs(&packs, &heads)?;

    let prefix = if sealed { launch.head.startup_slot_count } else { 0 };
    let Boot { imports, symbols, mut aliases, traits } = check_boot(src, head, prefix, sha, &mut scratch, cancel)?;
    let data_items = check_data(src, head, &launch, imports, sha, &mut scratch, cancel)?;
    let mut proof_table = None;
    let mut opaque = |section, hashes| -> Result<u64, S::Error> {
        let table = read_table(src, head, section, hashes, sha, &mut scratch)?;
        check_block_digests(src, head, section, &table, hashes, sha, &mut scratch, cancel)?;
        let len = BlockHead::decode(&table)?.raw_len;
        if sealed && section == FastProofs { proof_table = Some(table); } else { scratch.release(table.len()); }
        Ok(len)
    };
    let proofs_len = opaque(FastProofs, launch.proof_hashes)?;
    let names_len = opaque(FastNames, launch.name_hashes)?;
    let pool_len = opaque(FastDescPool, launch.desc_pool_hashes)?;
    let proofs = proof_table.as_deref().map(|t| BlockTable::open(t, head.row(FastProofs).stored_len)).transpose()?;
    check_chunk_digests(src, head, FastDict, launch.dict_hashes, sha, &mut scratch, cancel)?;

    // Startup rows, roots and constructors, by slot.
    let mut startup = StartupCursor::open(src, head, &launch, sha, &mut scratch, cancel)?;
    let mut roots: Vec<u32> = scratch.vec(launch.roots.len() + launch.ctors.len())?;
    for id in launch.roots.iter().chain(launch.ctors.iter()) { roots.push(id?); }
    roots.sort_unstable();
    roots.dedup();

    // FastColdDigests and FastColdMeta, one block of slots at a time.
    let meta_table = read_table(src, head, FastColdMeta, launch.meta_hashes, sha, &mut scratch)?;
    let meta = BlockTable::open(&meta_table, head.row(FastColdMeta).stored_len)?;
    if meta.head.raw_len != u64::from(total) * ColdMeta::LEN as u64 { return Err(WireError::Invalid { field: "cold meta rows" }.into()); }
    let limits = SlotLimits { total_syms: total, packs: packs.len() as u64, names_len, proofs_len };
    let bits = prefix_bits(total.into());
    let mut stored = scratch.bytes(meta.head.largest() as usize)?;
    let mut raw = scratch.bytes(meta.head.largest() as usize)?;
    let mut digests = scratch.bytes(total.min(META_ROWS) as usize * ColdDigest::LEN)?;
    let mut physical = Bits::new(total, &mut scratch)?;
    let mut next_alias = 0usize;
    let mut mapped = [0u32; 3];
    let (mut n_physical, mut n_shared, mut n_unselected) = (0u32, 0u32, 0u32);
    let mut profile = launch.profile_gens.iter().peekable();
    let mut next_root = 0usize;
    let mut sum = 0u128;
    for b in 0..meta.head.block_count {
        check_cancel(cancel)?;
        let hash = launch.meta_hashes.get(b as usize + 1)?;
        let n = decode_at(src, head, FastColdMeta, &meta, b, &mut stored, &mut raw, hash, sha)? / ColdMeta::LEN;
        let block = MetaBlock::new(&raw[..n * ColdMeta::LEN])?;
        let first = b * META_ROWS;
        let at = u64::from(first) * ColdDigest::LEN as u64;
        let rows = &mut digests[..n * ColdDigest::LEN];
        read_at(src, head, FastColdDigests, at, rows)?;
        for (c, chunk) in rows.chunks(DIGEST_CHUNK).enumerate() {
            if sha.sha256(chunk) != launch.digest_hashes.get((at / DIGEST_CHUNK as u64) as usize + c)? {
                return Err(WireError::Invalid { field: "image chunk sha256" }.into());
            }
        }
        for (i, m) in block.rows().enumerate() {
            let slot = first + i as u32;
            let digest = ColdDigest::decode(&rows[i * ColdDigest::LEN..][..ColdDigest::LEN])?;
            let gen = match profile.peek() {
                Some(Ok(g)) if g.slot_id == slot => {
                    let gen = g.generation;
                    profile.next();
                    gen
                }
                Some(Err(e)) => return Err((*e).into()),
                _ => 0,
            };
            let class = m.class(slot, &digest, gen, &limits)?;
            let flags = traits[slot as usize];
            require(flags & !(super::FastBootPlan::MODE | super::FastBootPlan::FN_PTR | super::FastBootPlan::O3) == 0, "boot slot flags")?;
            let o3 = flags & super::FastBootPlan::O3 != 0;
            require(!o3 || m.placed(), "unplaced O3 slot")?;
            match class {
                SlotClass::Physical | SlotClass::Shared => {
                    let tier = m.tier(gen)?;
                    require(o3 == (tier.rank >= crate::TierRank::O3Baseline)
                        && flags & super::FastBootPlan::MODE == tier.mode as u8, "boot slot tier")?;
                    physical.set(slot);
                    let place = Placement { pack_idx: m.pack_idx, frame_id: m.frame_id, raw_off: m.raw_off, raw_len: m.record_len() };
                    require(!sealed || m.pack_idx != 0, "sealed cold placement")?;
                    if class == SlotClass::Shared {
                        n_shared += 1;
                        src.shared(slot, &place, &digest.object_id)?;
                    } else {
                        match tier.rank {
                            crate::TierRank::O1 => mapped[0] += 1,
                            crate::TierRank::O3Baseline | crate::TierRank::O3Full => mapped[1] += 1,
                            crate::TierRank::O3Pgo => mapped[2] += 1,
                            _ => {}
                        }
                        n_physical += 1;
                        src.function(slot, &place, &digest.object_id)?;
                    }
                }
                SlotClass::Alias(target) => {
                    let claim = aliases.get_mut(next_alias).ok_or(WireError::Invalid { field: "boot alias count" })?;
                    require((claim.0, claim.1) == (target, slot), "boot alias target")?;
                    claim.2 = digest.family;
                    next_alias += 1;
                }
                SlotClass::Unselected => n_unselected += 1,
            }
            if roots.get(next_root) == Some(&slot) {
                if class == SlotClass::Unselected { return Err(WireError::Invalid { field: "launch root" }.into()); }
                next_root += 1;
            }
            if let Some(r) = startup.peek(src, head, cancel)?.filter(|r| r.slot_id == slot) {
                let align = u64::from(m.code_align()?);
                let ok = m.placed() && r.code_len > 0 && r.object_id == digest.object_id
                    && r.verdict_packed == m.verdict_packed() && (r.code_len, r.unwind_len) == (m.code_len, m.unwind_len)
                    && (if sealed { r.pack_idx == 0 && r.raw_len >= crate::record::startup::MIN_LEN as u64 }
                        else { (r.pack_idx, r.frame_id, r.raw_off, r.raw_len) == (m.pack_idx, m.frame_id, m.raw_off, m.record_len()) })
                    && r.exec_off % align == 0
                    && r.exec_off.checked_add(u64::from(r.code_len) + u64::from(r.unwind_len)).is_some_and(|end| end <= launch.head.exec_len);
                if !ok { return Err(WireError::Invalid { field: "startup winner" }.into()); }
                if let Some(proofs) = &proofs {
                    // Each winner reads and expands its certificate, so a block of them is slow.
                    check_cancel(cancel)?;
                    let place = Placement { pack_idx: 0, frame_id: r.frame_id, raw_off: r.raw_off, raw_len: r.raw_len };
                    src.function(slot, &place, &r.object_id)?;
                    src.startup_winner(slot, &m.resolved(), &digest, &launch, proofs)?;
                }
                startup.advance();
            }
            sum = sum.wrapping_add(key_term(slot, slot_key(&digest.sym, bits), sha));
        }
    }
    require(mapped == [launch.head.mapped_o1, launch.head.mapped_o3_baseline, launch.head.mapped_o3_pgo], "mapped tiers")?;
    require(next_alias == aliases.len(), "boot alias count")?;
    let startup_fns = startup.finish(head.row(FastStartupFns).sha256, &mut scratch)?;
    if next_root != roots.len() || profile.next().is_some() {
        return Err(WireError::Invalid { field: "launch slot" }.into());
    }
    scratch.release(stored.len() + raw.len() + digests.len() + traits.len());
    drop((stored, raw, digests, traits));
    if let Some(table) = proof_table { scratch.release(table.len()); }

    // Each alias forwards to a physical slot of its family. By target, so each digest chunk is
    // read once at most.
    aliases.sort_unstable();
    let digests_len = head.row(FastColdDigests).stored_len;
    let mut window = scratch.bytes(if aliases.is_empty() { 0 } else { digests_len.min(DIGEST_CHUNK as u64) as usize })?;
    let mut window_at = None;
    for &(t, _, family) in &aliases {
        let at = u64::from(t) * ColdDigest::LEN as u64;
        let chunk = at - at % DIGEST_CHUNK as u64;
        if window_at != Some(chunk) {
            check_cancel(cancel)?;
            let n = (digests_len - chunk).min(DIGEST_CHUNK as u64) as usize;
            read_at(src, head, FastColdDigests, chunk, &mut window[..n])?;
            require(sha.sha256(&window[..n]) == launch.digest_hashes.get((chunk / DIGEST_CHUNK as u64) as usize)?, "image chunk sha256")?;
            window_at = Some(chunk);
        }
        let row = &window[(at - chunk) as usize..][..ColdDigest::LEN];
        if !physical.get(t) || ColdDigest::decode(row)?.family != family { return Err(WireError::Invalid { field: "alias target" }.into()); }
    }
    scratch.release(window.len());
    drop(window);

    // FastSlotLookup: every slot once, at its key.
    let mut seen = Bits::new(total, &mut scratch)?;
    let mut last = None;
    let mut rows_sum = 0u128;
    let rows = lookup::<S, { SlotLookup::ROW }>(src, head, FastSlotLookup, launch.slot_lookup_hashes, sha, &mut scratch, cancel, |_, bucket, row| {
        let fp = u32::from_le_bytes(row[..4].try_into().unwrap());
        let slot = u32::from_le_bytes(row[4..].try_into().unwrap());
        require(slot < total && seen.set(slot) && last < Some((bucket, fp, slot)), "slot lookup row")?;
        last = Some((bucket, fp, slot));
        rows_sum = rows_sum.wrapping_add(key_term(slot, (bucket, fp), sha));
        Ok(())
    })?;
    require(rows == u64::from(total) && rows_sum == sum, "slot lookup keys")?;

    // FastDescLookup: descriptors in symbol order, each in its bucket, with a target in range.
    let mut last: Option<Digest32> = None;
    let mut symbol_count = 0u64;
    let descriptors = lookup::<S, { DescLookup::ROW }>(src, head, FastDescLookup, launch.desc_lookup_hashes, sha, &mut scratch, cancel,
        |desc_bits, bucket, row| {
            let sym = Digest32(row[..32].try_into().unwrap());
            let t = FastTarget::decode(row[32..].try_into().unwrap())?;
            symbol_count += u64::from(is_symbol(&t));
            require(!sym.is_zero() && last.is_none_or(|l| l < sym) && bucket_of(&sym, desc_bits) == bucket
                && FastBindings::direct(t).is_none(), "descriptor row")?;
            if matches!(t.tag, FastTag::Slot | FastTag::TierRec) {
                require(t.a < total && t.b == 0, "descriptor slot")?;
            } else {
                checked_range(t.b, t.a.into(), pool_len, "descriptor payload")?;
            }
            last = Some(sym);
            Ok(())
        })?;

    require(symbol_count == u64::from(symbols), "boot symbol count")?;
    let target_arch = launch.feature_stamps.iter().next().transpose()?.map(|s| s.0);
    Ok(ImageReport { launch: launch.head, target_arch, total_syms: total, physical: n_physical, shared: n_shared, aliases: aliases.len() as u32, unselected: n_unselected,
        descriptors, data_items, startup_fns, peak_scratch: scratch.peak })
}

/// A page in memory whose packs are not checked.
pub struct SliceSource<'a>(pub &'a [u8]);

impl ImageSource for SliceSource<'_> {
    type Error = WireError;

    fn read(&mut self, offset: u64, out: &mut [u8]) -> Result<(), WireError> {
        let end = checked_range(offset, out.len() as u64, self.0.len() as u64, "image read")?;
        out.copy_from_slice(&self.0[offset as usize..end as usize]);
        Ok(())
    }

    fn packs(&mut self, _: &[PackEntry], _: &[Digest32]) -> Result<(), WireError> { Ok(()) }
    fn function(&mut self, _: u32, _: &Placement, _: &Digest32) -> Result<(), WireError> { Ok(()) }
    fn data(&mut self, _: &FastDataMap) -> Result<(), WireError> { Ok(()) }
}

/// Checks a whole page in memory (that `entry` names, if given): every section's digest and
/// padding, [`verify_image`] over `src`, every certificate's expansion against its slot's
/// digest, every name as UTF-8, every slot's own symbol found at it, and no descriptor of a
/// slot's symbol.
pub fn check_image<S: ImageSource<Error = WireError>>(file: &[u8], entry: Option<&PageEntry>, src: &mut S, sha: &dyn Sha256, cancel: &dyn Cancel)
    -> Result<ImageReport, WireError> {
    let head = match entry {
        Some(entry) => {
            require(file.len() as u64 == entry.file_len, "page entry")?;
            ImageHead::open(file, entry, sha)?
        }
        None => ImageHead::parse(file, file.len() as u64)?,
    };
    let bytes = |s: ImageSection| { let r = head.range(s); &file[r.start as usize..r.end as usize] };
    for (section, row) in head.rows() {
        check_cancel(cancel)?;
        require(sha.sha256(bytes(section)) == row.sha256, "section sha256")?;
    }
    for gap in head.gaps() { require(file[gap.start as usize..gap.end as usize].iter().all(|b| *b == 0), "image padding")?; }
    let report = verify_image(&head, src, sha, cancel)?;

    let launch = ImageLaunch::decode(bytes(ImageSection::FastLaunch))?;
    let digests = FastRows::<ColdDigest>::decode(bytes(ImageSection::FastColdDigests))?;
    let meta = decode_blocks(bytes(ImageSection::FastColdMeta))?;
    let proofs = decode_blocks(bytes(ImageSection::FastProofs))?;
    let names = decode_blocks(bytes(ImageSection::FastNames))?;
    let env = crate::proofs::ProofEnv { feature_stamps: launch.feature_stamps, sealed_inputs: launch.head.sealed_inputs,
        cert_scopes: launch.cert_scopes, common: crate::proofs::common_contexts(sha) };
    let (shared, certs) = crate::proofs::SharedReads::decode(&proofs)?;
    let mut sym_of = |slot: u32| digests.get(slot as usize).map(|d| d.sym).map_err(|_| WireError::Invalid { field: "slot id" });
    let lookup = SlotLookup::decode(bytes(ImageSection::FastSlotLookup), head.total_syms())?;
    let mut expanded = Vec::new();
    for (b, block) in meta.chunks(META_ROWS as usize * ColdMeta::LEN).enumerate() {
        check_cancel(cancel)?;
        for (i, m) in MetaBlock::new(block)?.rows().enumerate() {
            let slot = (b * META_ROWS as usize + i) as u32;
            let digest = digests.get(slot as usize)?;
            let name = &names[m.name_off as usize..][..m.name_len as usize];
            require(core::str::from_utf8(name).is_ok(), "slot name")?;
            require(lookup.lookup(&digest.sym, &mut sym_of)? == Some(slot), "slot lookup")?;
            if m.raw_len == 0 { continue; }
            require(m.proof_off >= certs as u64, "certificate span")?;
            expanded.clear();
            crate::proofs::expand_cert(&proofs[m.proof_off as usize..][..m.proof_len as usize], &digest.sym, &env, &shared, &mut sym_of, sha,
                &mut expanded)?;
            if crate::proofs::cert_digest(&expanded, sha) != digest.cert_digest { return Err(WireError::Invalid { field: "certificate digest" }); }
        }
    }
    let desc = DescLookup::decode(bytes(ImageSection::FastDescLookup))?;
    for i in 0..desc.len() {
        require(lookup.lookup(&desc.row(i)?.0, &mut sym_of)?.is_none(), "descriptor of a slot")?;
    }
    Ok(report)
}
