//! [`Archive`]: a v3 file opened by its root, every block hashed before its first use.

use super::model::{Limits, Relocs};
use super::write::check_code;
use super::*;
use crate::frame::{lz4_decode, Sha256, LZ4_MAX_EXPANSION};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

/// An open archive over `bytes` (a mapping or a buffer), read from any number of threads.
/// Everything it returns came from blocks whose hashes the root covers.
pub struct Archive<B, S> {
    bytes: B,
    sha: S,
    header: Header,
    limits: Limits,
    hashes_at: usize,
    verified: Box<[AtomicU64]>,
    /// Blocks a reader is hashing now.
    claimed: Box<[AtomicU64]>,
    /// By app, the first word of its id once a search has read it, 0 before: a later search
    /// decodes no app of another id.
    apps: Box<[AtomicU64]>,
}

/// A decoded block of a section.
#[derive(Default)]
pub struct Block {
    bytes: Vec<u8>,
    /// Where each element of an items section starts, and the last one's end.
    starts: Vec<u32>,
}

impl Block {
    /// The bytes it takes in memory.
    pub fn decoded_len(&self) -> usize { self.bytes.len() + self.starts.len() * size_of::<u32>() }

    /// Decodes block `i` of a `section` of `count` from its stored bytes.
    fn decode(&mut self, section: Section, count: u64, i: u64, mut stored: &[u8]) -> Result<(), WireError> {
        let raw = match section.shape() {
            Shape::Raw(_) => return Err(WireError::Invalid { field: "raw section" }),
            Shape::Stream => (count - i * u64::from(BLOCK)).min(BLOCK.into()),
            Shape::Rows => row::block_len((count - i * u64::from(FN_ROWS)).min(FN_ROWS.into()) as usize) as u64,
            Shape::Items(_) => {
                let mut r = WireReader::new(stored);
                let raw = r.u32()?;
                stored = r.take(r.remaining())?;
                raw.into()
            }
        };
        // What a block decodes to is bounded by what is stored, so by the file.
        require(!stored.is_empty() && stored.len() as u64 <= raw && raw <= stored.len() as u64 * LZ4_MAX_EXPANSION, "block length")?;
        let raw = raw as usize;
        let Block { bytes: block, starts } = self;
        (block.clear(), starts.clear());
        block.try_reserve_exact(raw).map_err(|_| WireError::NoRoom { at: 0, need: raw })?;
        if stored.len() == raw {
            block.extend_from_slice(stored);
        } else {
            block.resize(raw, 0);
            lz4_decode(stored, &[], block)?;
        }
        if let Shape::Items(per) = section.shape() {
            let n = (count - i * u64::from(per)).min(per.into()) as usize;
            // Every size takes a byte at least.
            require(n <= raw, "item sizes")?;
            starts.try_reserve_exact(n + 1).map_err(|_| WireError::NoRoom { at: 0, need: n * 4 })?;
            let mut r = WireReader::new(block);
            let mut end = 0u64;
            for _ in 0..n {
                starts.push(end as u32);
                end = end.checked_add(uint(&mut r)?).filter(|&end| end <= raw as u64).ok_or(WireError::OutOfBounds { field: "item span" })?;
            }
            starts.push(end as u32);
            let first = raw - r.remaining();
            require(end <= r.remaining() as u64, "item span")?;
            for at in starts.iter_mut() { *at += first as u32; }
        }
        Ok(())
    }

    /// The app of APPS block `i`, which holds one.
    pub(super) fn app(&mut self, header: &Header, i: u64, stored: &[u8]) -> Result<App, WireError> {
        self.decode(Section::Apps, header.row(Section::Apps).count, i, stored)?;
        App::decode(&self.bytes[self.starts[0] as usize..self.starts[1] as usize], &Limits::of(header))
    }
}

/// Decoded blocks that several cursors of one archive share. What it keeps, and for how long, is
/// the receiver's choice: a block it does not have is decoded again.
pub trait Blocks: Send + Sync {
    fn get(&self, section: Section, block: u64) -> Option<Arc<Block>>;
    fn put(&self, section: Section, block: u64, bytes: &Arc<Block>);

    /// The block, from `decode` if it is not here. A receiver whose cursors read side by side has
    /// all but one of them wait here instead of decoding the same block. `decode` reads no other
    /// block through these.
    fn get_or_decode(&self, section: Section, block: u64, decode: &mut dyn FnMut() -> Result<Arc<Block>, WireError>) -> Result<Arc<Block>, WireError> {
        if let Some(hit) = self.get(section, block) { return Ok(hit); }
        let bytes = decode()?;
        self.put(section, block, &bytes);
        Ok(bytes)
    }
}

/// A reader's last decoded block of each section, so neighbouring reads decode it once. One cursor
/// serves one archive.
#[derive(Default)]
pub struct Cursor {
    held: [Option<Held>; SECTIONS],
    /// A span over more than one block.
    span: Vec<u8>,
    shared: Option<Arc<dyn Blocks>>,
}

struct Held {
    at: u64,
    block: Arc<Block>,
}

impl Cursor {
    /// A cursor that looks in `blocks` before it decodes, and leaves there what it decoded.
    pub fn sharing(blocks: Arc<dyn Blocks>) -> Self { Self { shared: Some(blocks), ..Self::default() } }

    #[cfg(test)]
    pub(super) fn span_capacity(&self) -> usize { self.span.capacity() }

    #[cfg(test)]
    pub(super) fn held(&self, section: Section) -> Option<&Arc<Block>> { self.held[section as usize].as_ref().map(|h| &h.block) }
}

/// A body as a linker takes it, borrowed from a [`Cursor`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkBody<'a> {
    pub text_len: u32,
    pub code: &'a [u8],
    pub unwind: &'a [u8],
    /// The outlined part's offset in the code and its unwind bytes.
    pub part: Option<(u32, &'a [u8])>,
    pub relocs: Vec<Reloc>,
}

impl<'a> LinkBody<'a> {
    /// The body of `place` from its bytes in FRAMES, with no relocations, and those beside it.
    fn decode(place: &FnPlace, bytes: &'a [u8], arch: TargetArch, limits: &Limits) -> Result<(Self, Relocs<'a>), WireError> {
        let FnPlace::Code { align, entry, code_len, unwind_len, .. } = *place else { return Err(WireError::Invalid { field: "function without code" }) };
        let mut r = WireReader::new(bytes);
        let (text_len, part_off, part_len) = (r.u32()?, r.u32()?, r.u32()?);
        require(part_off != 0 || part_len == 0, "part fields")?;
        let code = r.take(code_len as usize)?;
        let unwind = r.take(unwind_len as usize)?;
        let part_unwind = r.take(part_len as usize)?;
        let part = (part_off != 0).then_some((part_off, part_unwind));
        check_code(arch, code, text_len, entry, align, part.map(|p| p.0), &[])?;
        Ok((LinkBody { text_len, code, unwind, part, relocs: Vec::new() }, Relocs::new(r, *limits, code, arch)))
    }
}

impl<B: AsRef<[u8]>, S: Sha256> Archive<B, S> {
    /// Opens a whole file. `trusted` is the root the receiver holds from elsewhere (a signature,
    /// its own index); without one the file only proves itself intact. Reads the header and the
    /// block hashes, nothing else.
    pub fn open(bytes: B, trusted: Option<&Digest32>, sha: S) -> Result<Self, WireError> {
        let file = bytes.as_ref();
        let header = Header::decode(file)?;
        let len = header.file_len()?;
        if (file.len() as u64) < len { return Err(WireError::Truncated { at: file.len(), need: to_usize(len - file.len() as u64, "archive length")? }); }
        let hashes_at = to_usize(header.hashes_at()?, "archive length")?;
        if file.len() as u64 > len { return Err(WireError::Trailing { at: len as usize, left: file.len() - len as usize }); }
        let root = sha.sha256(&root_input(&file[..HEAD_LEN], &file[hashes_at..])?);
        if root != header.root || trusted.is_some_and(|t| *t != root) { return Err(WireError::CorruptBlock); }
        let limits = Limits::of(&header);
        let words = header.block_count()?.div_ceil(64);
        let [verified, claimed] = [(); 2].map(|_| (0..words).map(|_| AtomicU64::new(0)).collect());
        let apps = (0..header.count(Section::Apps)).map(|_| AtomicU64::new(0)).collect();
        Ok(Self { bytes, sha, header, limits, hashes_at, verified, claimed, apps })
    }

    pub fn header(&self) -> &Header { &self.header }

    pub fn bytes(&self) -> &B { &self.bytes }

    // -------------------------------------------------------- blocks

    /// Hashes block `i` of the file unless it was. Readers that need it at once leave it to the
    /// first of them for about as long as its pages take to arrive and a hash to run. One held up
    /// longer than that stops nobody: they then hash the block too.
    fn verify_block(&self, i: u64) -> Result<(), WireError> {
        const PATIENCE: u32 = 4096;
        let at = (i / 64) as usize;
        let bit = 1 << (i % 64);
        let (verified, claimed) = (&self.verified[at], &self.claimed[at]);
        let done = || verified.load(Ordering::Acquire) & bit != 0;
        if done() { return Ok(()); }
        let first = claimed.fetch_or(bit, Ordering::AcqRel) & bit == 0;
        if !first {
            let given_up = || claimed.load(Ordering::Acquire) & bit == 0;
            let wait = || (0..PATIENCE).any(|_| { core::hint::spin_loop(); done() || given_up() });
            if !wait() {
                // Sleeps for the pages the first reader may be waiting for.
                let r = self.header.block(i)?;
                for page in self.bytes.as_ref()[r.start as usize..r.end as usize].chunks(4096) { core::hint::black_box(page[0]); }
                wait();
            }
        }
        // An earlier claim may have ended just before this one.
        let hashed = if done() { Ok(()) } else { self.hash_block(i) };
        if hashed.is_ok() { verified.fetch_or(bit, Ordering::Release); }
        if first { claimed.fetch_and(!bit, Ordering::Release); }
        hashed
    }

    fn hash_block(&self, i: u64) -> Result<(), WireError> {
        let file = self.bytes.as_ref();
        let r = self.header.block(i)?;
        let hash = &file[self.hashes_at + i as usize * Digest32::LEN..][..Digest32::LEN];
        if self.sha.sha256(&file[r.start as usize..r.end as usize]).0 != *hash { return Err(WireError::CorruptBlock); }
        Ok(())
    }

    /// Hashes every block. A receiver that imports a file does this before it keeps it.
    pub fn verify(&self) -> Result<(), WireError> { (0..self.header.block_count()?).try_for_each(|i| self.verify_block(i)) }

    /// Verified bytes of `section`.
    fn stored(&self, section: Section, off: u64, len: u64) -> Result<&[u8], WireError> {
        let end = checked_range(off, len, self.header.row(section).len, "section bytes")?;
        if len == 0 { return Ok(&[]); }
        let base = self.header.range(section).start;
        for i in (base + off) / u64::from(BLOCK)..(base + end).div_ceil(BLOCK.into()) { self.verify_block(i)?; }
        Ok(&self.bytes.as_ref()[(base + off) as usize..(base + end) as usize])
    }

    fn raw_row(&self, section: Section, i: u32, width: usize) -> Result<&[u8], WireError> {
        below(i.into(), self.header.count(section), "section row")?;
        self.stored(section, u64::from(i) * width as u64, width as u64)
    }

    /// Block `i`'s end among the stored blocks.
    fn end(&self, section: Section, i: u64) -> Result<u64, WireError> {
        let row = self.stored(section, i * 8, 8)?;
        Ok(u64::from_le_bytes(core::array::from_fn(|b| row[b])))
    }

    /// Block `i` of `section`, decoded into `cur` unless it is there.
    fn load<'c>(&self, section: Section, i: u64, cur: &'c mut Cursor) -> Result<&'c Block, WireError> {
        let held = &mut cur.held[section as usize];
        // Take the old block out before decoding so an error leaves the slot empty.
        let previous = held.take_if(|h| h.at != i);
        if let Some(hit) = held { return Ok(&hit.block); }
        let mut previous = previous.map(|h| h.block);
        let mut decode = || self.decode_block(section, i, previous.take());
        let block = match &cur.shared {
            Some(shared) => shared.get_or_decode(section, i, &mut decode)?,
            None => decode()?,
        };
        Ok(&held.insert(Held { at: i, block }).block)
    }

    /// Block `i` of `section` in the space of `previous`, unless another cursor still reads that.
    fn decode_block(&self, section: Section, i: u64, previous: Option<Arc<Block>>) -> Result<Arc<Block>, WireError> {
        let count = self.header.row(section).count;
        let mut block = previous.unwrap_or_default();
        if Arc::get_mut(&mut block).is_none() { block = Arc::default(); }
        let at = self.stored_block(section, i)?;
        Arc::get_mut(&mut block).expect("a block of its own").decode(section, count, i, self.stored(section, at.start, at.end - at.start)?)?;
        Ok(block)
    }

    /// Where the stored bytes of block `i` lie in `section`.
    fn stored_block(&self, section: Section, i: u64) -> Result<Range<u64>, WireError> {
        let blocks = section.blocks(self.header.row(section).count);
        require(i < blocks, "block index")?;
        let start = if i == 0 { 0 } else { self.end(section, i - 1)? };
        let len = self.end(section, i)?.checked_sub(start).ok_or(WireError::Invalid { field: "block order" })?;
        let at = checked_range(blocks * 8, start, u64::MAX, "block range")?;
        Ok(at..checked_range(at, len, u64::MAX, "block range")?)
    }

    /// Where the file stores blocks `blocks` of a `section` that is not raw, for a receiver that
    /// reads ahead. Nothing in them is checked yet.
    pub fn stored_blocks(&self, section: Section, blocks: Range<u64>) -> Result<Range<u64>, WireError> {
        if blocks.is_empty() { return Ok(0..0); }
        let row = self.header.range(section);
        let (first, last) = (self.stored_block(section, blocks.start)?, self.stored_block(section, blocks.end - 1)?);
        require(last.end <= row.end - row.start, "block range")?;
        Ok(row.start + first.start..row.start + last.end)
    }

    /// `len` decoded bytes of a stream section.
    fn stream<'c>(&self, section: Section, off: u64, len: u64, cur: &'c mut Cursor) -> Result<&'c [u8], WireError> {
        let end = checked_range(off, len, self.header.row(section).count, "stream span")?;
        if len == 0 { return Ok(&[]); }
        let size = u64::from(BLOCK);
        let (first, last) = (off / size, (end - 1) / size);
        if first == last {
            let base = first * size;
            return Ok(&self.load(section, first, cur)?.bytes[(off - base) as usize..(end - base) as usize]);
        }
        let mut span = core::mem::take(&mut cur.span);
        span.clear();
        self.write_blocks(section, off..end, cur, &mut span)?;
        cur.span = span;
        Ok(&cur.span)
    }

    /// Pieces of a checked stream span, in order, directly to their owner.
    fn write_blocks(&self, section: Section, range: core::ops::Range<u64>, cur: &mut Cursor, out: &mut impl WireWriter) -> Result<(), WireError> {
        if range.is_empty() { return Ok(()); }
        let size = u64::from(BLOCK);
        for i in range.start / size..=(range.end - 1) / size {
            let block = self.load(section, i, cur)?;
            let base = i * size;
            out.put(&block.bytes[range.start.saturating_sub(base) as usize..(range.end - base).min(size) as usize])?;
        }
        Ok(())
    }

    /// Item `i` of an items section.
    fn item<'c>(&self, section: Section, i: u32, cur: &'c mut Cursor) -> Result<&'c [u8], WireError> {
        let Shape::Items(per) = section.shape() else { return Err(WireError::Invalid { field: "item section" }) };
        let count = self.header.count(section);
        below(i.into(), count, "section item")?;
        let block = self.load(section, (i / per).into(), cur)?;
        let n = (i % per) as usize;
        Ok(&block.bytes[block.starts[n] as usize..block.starts[n + 1] as usize])
    }

    /// What a section decodes to.
    pub fn decoded_len(&self, section: Section) -> Result<u64, WireError> {
        let row = self.header.row(section);
        let blocks = section.blocks(row.count);
        match section.shape() {
            Shape::Raw(_) => Ok(row.len),
            Shape::Stream => Ok(row.count),
            Shape::Rows => Ok((0..blocks).map(|i| row::block_len((row.count - i * u64::from(FN_ROWS)).min(FN_ROWS.into()) as usize) as u64).sum()),
            Shape::Items(_) => (0..blocks).try_fold(0u64, |sum, i| {
                let start = if i == 0 { 0 } else { self.end(section, i - 1)? };
                let at = checked_range(blocks * 8, start, u64::MAX, "block range")?;
                let raw = WireReader::new(self.stored(section, at, 4)?).u32()?;
                sum.checked_add(raw.into()).ok_or(WireError::Overflow { field: "decoded length" })
            }),
        }
    }

    // -------------------------------------------------------- elements

    pub fn string<'c>(&self, id: u32, cur: &'c mut Cursor) -> Result<&'c str, WireError> {
        core::str::from_utf8(self.item(Section::Strings, id, cur)?).map_err(|_| WireError::Invalid { field: "string" })
    }

    pub fn node(&self, id: u32, cur: &mut Cursor) -> Result<Node, WireError> { Node::decode(id, self.item(Section::Dict, id, cur)?) }

    pub fn stamp(&self, id: u32) -> Result<Stamp, WireError> { Stamp::decode(self.raw_row(Section::Stamps, id, Stamp::LEN)?, self.header.arch) }

    pub fn fn_key(&self, ordinal: u32) -> Result<Key, WireError> { self.key(Section::FnKeys, ordinal) }

    fn key(&self, section: Section, i: u32) -> Result<Key, WireError> {
        let row = self.raw_row(section, i, KEY_LEN)?;
        Ok(Key(core::array::from_fn(|b| row[b])))
    }

    /// The first row in `keys` not below `key`. Digests spread evenly, so the search starts where
    /// an even spread puts the key and doubles its reach until it brackets it.
    fn lower_bound(&self, keys: Section, key: &Key) -> Result<u32, WireError> {
        let count = self.header.count(keys);
        let head = u64::from_be_bytes(core::array::from_fn(|b| key.0[b]));
        let guess = (u128::from(head) * u128::from(count) >> 64) as u32;
        let (mut lo, mut hi, mut reach) = (0, count, 16u32);
        // Below `lo` every key is smaller; at `hi` and above none is.
        if guess < count && self.key(keys, guess)? < *key {
            lo = guess + 1;
            while let Some(at) = lo.checked_add(reach).filter(|&at| at < hi) {
                if self.key(keys, at)? >= *key { hi = at; break; }
                lo = at + 1;
                reach = reach.saturating_mul(2);
            }
        } else {
            hi = guess.min(count);
            while let Some(at) = hi.checked_sub(reach) {
                if self.key(keys, at)? < *key { lo = at + 1; break; }
                hi = at;
                reach = reach.saturating_mul(2);
            }
        }
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.key(keys, mid)? < *key { lo = mid + 1; } else { hi = mid; }
        }
        Ok(lo)
    }

    fn position(&self, keys: Section, key: &Key) -> Result<Option<u32>, WireError> {
        let at = self.lower_bound(keys, key)?;
        Ok((at < self.header.count(keys) && self.key(keys, at)? == *key).then_some(at))
    }

    /// The rows of symbol `key`: none, one, or its variants. The first is its ordinal.
    pub fn find_fn(&self, key: &Key) -> Result<Range<u32>, WireError> {
        let start = self.lower_bound(Section::FnKeys, key)?;
        let mut end = start;
        while end < self.limits.fns && self.fn_key(end)? == *key { end += 1; }
        Ok(start..end)
    }

    pub fn find_desc(&self, key: &Key) -> Result<Option<u32>, WireError> { self.position(Section::DescKeys, key) }

    pub fn find_data(&self, key: &Key) -> Result<Option<u32>, WireError> { self.position(Section::DataKeys, key) }

    /// The row `app` runs for the symbol whose first row is `ordinal`; None if it has none.
    pub fn pick(&self, app: &App, ordinal: u32) -> Result<Option<u32>, WireError> {
        let Some(&row) = app.slots.get(app.slots.partition_point(|&s| s < ordinal)) else { return Ok(None) };
        Ok((row == ordinal || self.fn_key(row)? == self.fn_key(ordinal)?).then_some(row))
    }

    pub fn row(&self, ordinal: u32, cur: &mut Cursor) -> Result<FnRow, WireError> {
        below(ordinal.into(), self.limits.fns, "function ordinal")?;
        let block = ordinal / FN_ROWS;
        let rows = (self.limits.fns - block * FN_ROWS).min(FN_ROWS) as usize;
        FnRow::decode(&self.load(Section::Fns, block.into(), cur)?.bytes, rows, (ordinal % FN_ROWS) as usize, &self.limits)
    }

    /// The body `place` names: one or two decoded blocks of FRAMES.
    pub fn body<'c>(&self, place: &FnPlace, cur: &'c mut Cursor) -> Result<LinkBody<'c>, WireError> {
        let (mut body, relocs) = self.body_parts(place, cur)?;
        body.relocs.reserve_exact(relocs.size_hint().1.unwrap_or(0));
        for r in relocs { body.relocs.push(r?); }
        Ok(body)
    }

    /// As [`Archive::body`], with `relocs` left empty: the iterator decodes and checks each as it
    /// is taken. The body is good once every one of them was.
    pub fn body_parts<'c>(&self, place: &FnPlace, cur: &'c mut Cursor) -> Result<(LinkBody<'c>, impl Iterator<Item = Result<Reloc, WireError>> + 'c), WireError> {
        let FnPlace::Code { offset, record_len, .. } = *place else { return Err(WireError::Invalid { field: "function without code" }) };
        LinkBody::decode(place, self.stream(Section::Frames, offset, record_len.into(), cur)?, self.header.arch, &self.limits)
    }

    pub fn edges(&self, row: &FnRow, cur: &mut Cursor) -> Result<Vec<Edge>, WireError> {
        let mut edges = Vec::new();
        self.each_edge(row, cur, |e| Ok(edges.push(e)))?;
        Ok(edges)
    }

    /// Passes each edge of a function to `f`, in order.
    pub fn each_edge(&self, row: &FnRow, cur: &mut Cursor, f: impl FnMut(Edge) -> Result<(), WireError>) -> Result<(), WireError> {
        Edge::each(self.stream(Section::Edges, row.edge_off, row.edge_len.into(), cur)?, &self.limits, f)
    }

    /// The function's line table, empty if it has none.
    pub fn lines(&self, row: &FnRow, cur: &mut Cursor) -> Result<Lines, WireError> {
        // Code bounds the rows; the exact text length is the body's, and no lookup needs it.
        let limit = if let FnPlace::Code { code_len, .. } = row.place { code_len } else { 0 };
        Lines::decode(self.stream(Section::Lines, row.line_off, row.line_len.into(), cur)?, self.header.arch, limit, self.limits.strings)
    }

    /// Where the instruction at `pc` in function `ordinal` comes from: the innermost inlined call
    /// first, the function itself last. Empty if the function has no rows there.
    pub fn resolve(&self, ordinal: u32, pc: u32, cur: &mut Cursor) -> Result<Vec<SourceFrame>, WireError> {
        let row = self.row(ordinal, cur)?;
        let FnPlace::Code { code_len, .. } = row.place else { return Ok(Vec::new()) };
        if pc >= code_len { return Ok(Vec::new()); }
        let lines = self.lines(&row, cur)?;
        let Some(at) = lines.row_at(pc) else { return Ok(Vec::new()) };
        lines.frames(at).map(|(function, file, line, column)| Ok(SourceFrame { function: self.string(function.unwrap_or(row.name), cur)?.into(),
            file: self.string(file, cur)?.into(), line, column })).collect()
    }

    pub fn desc(&self, ordinal: u32, cur: &mut Cursor) -> Result<Desc, WireError> {
        Desc::decode(self.key(Section::DescKeys, ordinal)?, self.item(Section::Descs, ordinal, cur)?, &self.limits)
    }

    /// The object and its initial image.
    pub fn data(&self, ordinal: u32, cur: &mut Cursor) -> Result<Data, WireError> { self.data_image(self.data_item(ordinal, cur)?, cur) }

    /// The object without its initial image.
    pub fn data_item(&self, ordinal: u32, cur: &mut Cursor) -> Result<DataItem, WireError> {
        let mut relocs = Vec::new();
        let mut item = self.data_item_into(ordinal, cur, &mut relocs)?;
        item.data.relocs = relocs;
        Ok(item)
    }

    /// As [`Archive::data_item`], with the relocations appended to `relocs` instead: a reader of
    /// many objects keeps them in one list.
    pub fn data_item_into(&self, ordinal: u32, cur: &mut Cursor, relocs: &mut Vec<Reloc>) -> Result<DataItem, WireError> {
        Data::decode(self.key(Section::DataKeys, ordinal)?, self.item(Section::Data, ordinal, cur)?, &self.limits, relocs)
    }

    /// `len` initial bytes at `at`, as a [`DataItem`] names them.
    pub fn image<'c>(&self, at: u64, len: u64, cur: &'c mut Cursor) -> Result<&'c [u8], WireError> { self.stream(Section::DataImage, at, len, cur) }

    /// Fills a placed object's final storage without building a second image
    /// in the cursor. A corrupt block can leave a prefix written.
    pub fn copy_image(&self, at: u64, out: &mut [u8], cur: &mut Cursor) -> Result<(), WireError> {
        let section = Section::DataImage;
        let end = checked_range(at, out.len() as u64, self.header.row(section).count, "stream span")?;
        let mut dest = crate::codec::SliceWriter::new(out);
        self.write_blocks(section, at..end, cur, &mut dest)?;
        dest.finish()
    }

    fn data_image(&self, DataItem { mut data, image }: DataItem, cur: &mut Cursor) -> Result<Data, WireError> {
        if let Some(at) = image { data.init.put(self.stream(Section::DataImage, at, data.size, cur)?)?; }
        data.check()?;
        Ok(data)
    }

    pub fn app_count(&self) -> u32 { self.header.count(Section::Apps) }

    /// The app whose id has this digest.
    pub fn find_app(&self, id: &Digest32, cur: &mut Cursor) -> Result<Option<App>, WireError> {
        let word = |id: &[u8]| id.first_chunk().map_or(0, |w| u64::from_le_bytes(*w));
        for (i, known) in (0..).zip(&self.apps) {
            let seen = known.load(Ordering::Relaxed);
            if seen != 0 && seen != word(&id.0) { continue; }
            // An app starts with its id.
            let app = self.item(Section::Apps, i, cur)?;
            known.store(word(app), Ordering::Relaxed);
            if app.starts_with(&id.0) { return self.app(i, cur).map(Some); }
        }
        Ok(None)
    }

    pub fn app(&self, i: u32, cur: &mut Cursor) -> Result<App, WireError> { App::decode(self.item(Section::Apps, i, cur)?, &self.limits) }

    // -------------------------------------------------------- the whole archive

    /// Every function in ordinal order, with its row.
    pub fn functions(&self, mut each: impl FnMut(u32, &FnRow, &mut Cursor) -> Result<(), WireError>) -> Result<(), WireError> {
        let (mut rows, mut cur) = (Cursor::default(), Cursor::default());
        (0..self.limits.fns).try_for_each(|i| each(i, &self.row(i, &mut rows)?, &mut cur))
    }

    /// The archive decoded: [`Model::encode`] writes the same content again.
    pub fn model(&self) -> Result<Model, WireError> {
        let mut cur = Cursor::default();
        let mut functions = Vec::new();
        // A cursor per section, each of which is read in its own order.
        let (mut edges, mut lines, mut image) = (Cursor::default(), Cursor::default(), Cursor::default());
        self.functions(|i, row, cur| {
            let body = match row.place {
                FnPlace::Absent => Body::Absent,
                FnPlace::Alias(target) => Body::Alias(target),
                FnPlace::Code { verdict, stamp, align, frame_size, entry, .. } => {
                    let b = self.body(&row.place, cur)?;
                    Body::Code(Code { verdict, stamp, align, frame_size, entry, text_len: b.text_len, code: b.code.into(), unwind: b.unwind.into(),
                        part: b.part.map(|(offset, unwind)| Part { offset, unwind: unwind.into() }), relocs: b.relocs })
                }
            };
            functions.push(Function { key: self.fn_key(i)?, node: row.node, name: row.name, body, edges: self.edges(row, &mut edges)?, lines: self.lines(row, &mut lines)? });
            Ok(())
        })?;
        let limits = &self.limits;
        Ok(Model {
            arch: self.header.arch,
            domain: self.header.domain,
            strings: (0..limits.strings).map(|i| self.string(i, &mut cur).map(String::from)).collect::<Result<_, _>>()?,
            nodes: (0..limits.nodes).map(|i| self.node(i, &mut cur)).collect::<Result<_, _>>()?,
            stamps: (0..limits.stamps).map(|i| self.stamp(i)).collect::<Result<_, _>>()?,
            functions,
            descs: (0..limits.descs).map(|i| self.desc(i, &mut cur)).collect::<Result<_, _>>()?,
            data: (0..limits.data).map(|i| self.data_image(self.data_item(i, &mut cur)?, &mut image)).collect::<Result<_, _>>()?,
            apps: (0..self.app_count()).map(|i| self.app(i, &mut cur)).collect::<Result<_, _>>()?,
        })
    }

    /// Checks the whole archive: every hash, every element's rules, and that its content is laid
    /// out in the one way [`Model::encode`] lays it out. Decodes everything: for tools and tests;
    /// a receiver relies on [`Archive::verify`] and the checks each read makes.
    pub fn check(&self) -> Result<Model, WireError> {
        self.verify()?;
        let model = self.model()?;
        let plain = model.plain()?;
        let mut cur = Cursor::default();
        for section in Section::ALL {
            let row = self.header.row(section);
            let mut same = row.count == plain.counts[section as usize];
            if let Shape::Raw(_) = section.shape() {
                same = same && self.stored(section, 0, row.len)? == plain.bytes[section as usize];
            } else {
                let blocks = section.blocks(row.count);
                for i in 0..blocks { same = same && plain.block(section, i as usize) == Some(&self.load(section, i, &mut cur)?.bytes[..]); }
                same = same && (blocks == 0 || Some(self.end(section, blocks - 1)?) == row.len.checked_sub(blocks * 8));
            }
            require(same, section.name())?;
        }
        Ok(model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::TargetArch;
    use alloc::format;
    use core::sync::atomic::AtomicUsize;
    use std::sync::Barrier;

    /// Counts the blocks it hashes. The digest is a sum: only equality matters here.
    #[derive(Clone, Default)]
    struct Counting(Arc<AtomicUsize>);

    impl Sha256 for Counting {
        fn sha256(&self, bytes: &[u8]) -> Digest32 {
            self.0.fetch_add(1, Ordering::Relaxed);
            let mut out = [0u8; 32];
            for (i, b) in bytes.iter().enumerate() { out[i % 32] = out[i % 32].rotate_left(1) ^ b; }
            Digest32(out)
        }
    }

    fn archive() -> (Archive<Vec<u8>, Counting>, Arc<AtomicUsize>) {
        let sha = Counting::default();
        let strings = (0..2000).map(|n| format!("name {n:04}")).collect();
        let model = Model { arch: TargetArch::Aarch64, domain: Digest32([1; 32]), strings, nodes: Vec::new(), stamps: Vec::new(), functions: Vec::new(),
            descs: Vec::new(), data: Vec::new(), apps: Vec::new() };
        let bytes = model.encode(&sha, &|src, out| out.put(src)).unwrap();
        (Archive::open(bytes, None, sha.clone()).unwrap(), sha.0)
    }

    #[test]
    fn a_checked_block_is_hashed_once_and_a_bad_one_never_passes() {
        let (file, hashes) = archive();
        let count = file.header.block_count().unwrap() as usize;
        hashes.store(0, Ordering::Relaxed);
        file.verify().unwrap();
        file.verify().unwrap();
        assert_eq!(hashes.load(Ordering::Relaxed), count);
        assert!(file.claimed.iter().all(|w| w.load(Ordering::Relaxed) == 0), "a claim outlived its hash");
        // A reader that never ends its claim holds up nobody.
        let (file, _) = archive();
        file.claimed[0].store(1, Ordering::Relaxed);
        file.verify_block(0).unwrap();
        // A changed block fails for each reader, and leaves no claim.
        let (mut file, _) = archive();
        let at = file.header.block(0).unwrap().start as usize;
        file.bytes[at + 1] ^= 1;
        for _ in 0..2 { assert_eq!(file.verify_block(0), Err(WireError::CorruptBlock)); }
        assert_eq!((file.verified[0].load(Ordering::Relaxed) & 1, file.claimed[0].load(Ordering::Relaxed)), (0, 0));
    }

    #[test]
    fn a_second_search_decodes_no_other_app() {
        #[derive(Default)]
        struct Decoded(AtomicUsize);
        impl Blocks for Decoded {
            fn get(&self, _: Section, _: u64) -> Option<Arc<Block>> { None }
            fn put(&self, _: Section, _: u64, _: &Arc<Block>) { self.0.fetch_add(1, Ordering::Relaxed); }
        }
        let sha = Counting::default();
        let id = |n: u8| Digest32([n; 32]);
        let function = Function { key: Key([1; KEY_LEN]), node: 0, name: 0, body: Body::Absent, edges: Vec::new(), lines: Lines::default() };
        let app = |n: u8| App { id: id(n), seal: id(n), label: 0, entry: 0, main: 0, lang_item: None, ctors: Vec::new(), callbacks: Vec::new(),
            startup: Vec::new(), data: Vec::new(), boot: Vec::new(), slots: [0].into() };
        let model = Model { arch: TargetArch::Aarch64, domain: id(1), strings: [String::from("main")].into(), nodes: [Node { bytes: [7].into(), children: Vec::new() }].into(),
            stamps: Vec::new(), functions: [function].into(), descs: Vec::new(), data: Vec::new(), apps: (1..=3).map(app).collect() };
        let file = Archive::open(model.encode(&sha, &|src, out| out.put(src)).unwrap(), None, sha).unwrap();
        let find = |n: u8| {
            let blocks = Arc::new(Decoded::default());
            let found = file.find_app(&id(n), &mut Cursor::sharing(blocks.clone())).unwrap();
            assert_eq!(found.map(|a| a.id), (n <= 3).then_some(id(n)));
            blocks.0.load(Ordering::Relaxed)
        };
        assert_eq!([3, 3, 1, 9].map(find), [3, 1, 1, 0]);
    }

    #[test]
    fn stored_blocks_name_the_bytes_a_decode_reads() {
        let (file, _) = archive();
        let section = Section::Strings;
        let row = file.header.range(section);
        let blocks = section.blocks(file.header.row(section).count);
        assert!(blocks > 1);
        let each: Vec<_> = (0..blocks).map(|i| file.stored_blocks(section, i..i + 1).unwrap()).collect();
        assert!(each.windows(2).all(|p| p[0].end == p[1].start));
        assert_eq!((each[0].start, each.last().unwrap().end), (row.start + blocks * 8, row.end));
        assert_eq!(file.stored_blocks(section, 0..blocks).unwrap(), each[0].start..row.end);
        assert!(file.stored_blocks(section, 0..blocks + 1).is_err());
    }

    #[test]
    fn cursors_side_by_side_share_one_decode() {
        /// Holds one block at a time to its first reader.
        #[derive(Default)]
        struct Table(std::sync::Mutex<Option<Arc<Block>>>, AtomicUsize);
        impl Blocks for Table {
            fn get(&self, _: Section, _: u64) -> Option<Arc<Block>> { self.0.lock().unwrap().clone() }
            fn put(&self, _: Section, _: u64, _: &Arc<Block>) { unreachable!("decoded under the claim") }
            fn get_or_decode(&self, _: Section, _: u64, decode: &mut dyn FnMut() -> Result<Arc<Block>, WireError>) -> Result<Arc<Block>, WireError> {
                let mut held = self.0.lock().unwrap();
                if held.is_none() {
                    self.1.fetch_add(1, Ordering::Relaxed);
                    *held = Some(decode()?);
                }
                Ok(held.clone().unwrap())
            }
        }
        let (file, _) = archive();
        let (table, start) = (Arc::new(Table::default()), Barrier::new(4));
        std::thread::scope(|s| for _ in 0..4 {
            s.spawn(|| {
                let mut cur = Cursor::sharing(table.clone());
                start.wait();
                assert_eq!(file.string(3, &mut cur).unwrap(), "name 0003");
            });
        });
        assert_eq!(table.1.load(Ordering::Relaxed), 1);
    }
}
