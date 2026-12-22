//! [`Archive`]: a v3 file opened by its root, every block hashed before its first use.

use super::model::{DataItem, Limits};
use super::write::check_code;
use super::*;
use crate::frame::{lz4_decode, Sha256, LZ4_MAX_EXPANSION};
use alloc::boxed::Box;
use alloc::string::String;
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
}

/// A reader's decoded block, so neighbouring reads decode it once. One cursor serves one archive.
#[derive(Default)]
pub struct Cursor {
    at: Option<(Section, u64)>,
    block: Vec<u8>,
    /// A span over more than one block.
    span: Vec<u8>,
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
    /// The body of `place` from its bytes in FRAMES.
    fn decode(place: &FnPlace, bytes: &'a [u8], arch: TargetArch, limits: &Limits) -> Result<Self, WireError> {
        let FnPlace::Code { align, entry, code_len, unwind_len, .. } = *place else { return Err(WireError::Invalid { field: "function without code" }) };
        let mut r = WireReader::new(bytes);
        let (text_len, part_off, part_len) = (r.u32()?, r.u32()?, r.u32()?);
        require(part_off != 0 || part_len == 0, "part fields")?;
        let code = r.take(code_len as usize)?;
        let unwind = r.take(unwind_len as usize)?;
        let part_unwind = r.take(part_len as usize)?;
        let relocs = Reloc::get_all(&mut r, limits)?;
        let part = (part_off != 0).then_some((part_off, part_unwind));
        check_code(arch, code, text_len, entry, align, part.map(|p| p.0), &relocs)?;
        Ok(LinkBody { text_len, code, unwind, part, relocs })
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
        let limits = Limits { strings: header.count(Section::Strings), nodes: header.count(Section::Dict), stamps: header.count(Section::Stamps),
            fns: header.count(Section::Fns), descs: header.count(Section::Descs), data: header.count(Section::Data) };
        let verified = (0..header.block_count()?.div_ceil(64)).map(|_| AtomicU64::new(0)).collect();
        Ok(Self { bytes, sha, header, limits, hashes_at, verified })
    }

    pub fn header(&self) -> &Header { &self.header }

    // -------------------------------------------------------- blocks

    /// Hashes block `i` of the file unless it was.
    fn verify_block(&self, i: u64) -> Result<(), WireError> {
        let word = &self.verified[(i / 64) as usize];
        let bit = 1 << (i % 64);
        if word.load(Ordering::Acquire) & bit != 0 { return Ok(()); }
        let file = self.bytes.as_ref();
        let r = self.header.block(i)?;
        let hash = &file[self.hashes_at + i as usize * Digest32::LEN..][..Digest32::LEN];
        if self.sha.sha256(&file[r.start as usize..r.end as usize]).0 != *hash { return Err(WireError::CorruptBlock); }
        word.fetch_or(bit, Ordering::Release);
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

    /// Decodes block `i` of `section` into `cur`.
    fn load<'c>(&self, section: Section, i: u64, cur: &'c mut Cursor) -> Result<&'c [u8], WireError> {
        if cur.at == Some((section, i)) { return Ok(&cur.block); }
        cur.at = None;
        let count = self.header.row(section).count;
        let blocks = section.blocks(count);
        require(i < blocks, "block index")?;
        let start = if i == 0 { 0 } else { self.end(section, i - 1)? };
        let len = self.end(section, i)?.checked_sub(start).ok_or(WireError::Invalid { field: "block order" })?;
        let at = checked_range(blocks * 8, start, u64::MAX, "block range")?;
        let mut stored = self.stored(section, at, len)?;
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
        cur.block.clear();
        cur.block.try_reserve_exact(raw).map_err(|_| WireError::NoRoom { at: 0, need: raw })?;
        if stored.len() == raw {
            cur.block.extend_from_slice(stored);
        } else {
            cur.block.resize(raw, 0);
            lz4_decode(stored, &[], &mut cur.block)?;
        }
        cur.at = Some((section, i));
        Ok(&cur.block)
    }

    /// `len` decoded bytes of a stream section.
    fn stream<'c>(&self, section: Section, off: u64, len: u64, cur: &'c mut Cursor) -> Result<&'c [u8], WireError> {
        let end = checked_range(off, len, self.header.row(section).count, "stream span")?;
        if len == 0 { return Ok(&[]); }
        let size = u64::from(BLOCK);
        let (first, last) = (off / size, (end - 1) / size);
        if first == last {
            let base = first * size;
            return Ok(&self.load(section, first, cur)?[(off - base) as usize..(end - base) as usize]);
        }
        let mut span = core::mem::take(&mut cur.span);
        span.clear();
        for i in first..=last {
            let block = self.load(section, i, cur)?;
            let base = i * size;
            span.put(&block[off.saturating_sub(base) as usize..(end - base).min(size) as usize])?;
        }
        cur.span = span;
        Ok(&cur.span)
    }

    /// Item `i` of an items section.
    fn item<'c>(&self, section: Section, i: u32, cur: &'c mut Cursor) -> Result<&'c [u8], WireError> {
        let Shape::Items(per) = section.shape() else { return Err(WireError::Invalid { field: "item section" }) };
        let count = self.header.count(section);
        below(i.into(), count, "section item")?;
        let group = i / per;
        let mut r = WireReader::new(self.load(section, group.into(), cur)?);
        let (mut off, mut len) = (0u64, 0u64);
        for n in group * per..count.min((group * per).saturating_add(per)) {
            let next = uint(&mut r)?;
            if n < i { off = off.checked_add(next).ok_or(WireError::Overflow { field: "item span" })?; }
            if n == i { len = next; }
        }
        let items = r.take(r.remaining())?;
        let end = checked_range(off, len, items.len() as u64, "item span")?;
        Ok(&items[off as usize..end as usize])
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
        FnRow::decode(self.load(Section::Fns, block.into(), cur)?, rows, (ordinal % FN_ROWS) as usize, &self.limits)
    }

    /// The body `place` names: one or two decoded blocks of FRAMES.
    pub fn body<'c>(&self, place: &FnPlace, cur: &'c mut Cursor) -> Result<LinkBody<'c>, WireError> {
        let FnPlace::Code { offset, record_len, .. } = *place else { return Err(WireError::Invalid { field: "function without code" }) };
        LinkBody::decode(place, self.stream(Section::Frames, offset, record_len.into(), cur)?, self.header.arch, &self.limits)
    }

    pub fn edges(&self, row: &FnRow, cur: &mut Cursor) -> Result<Vec<Edge>, WireError> {
        Edge::get_all(self.stream(Section::Edges, row.edge_off, row.edge_len.into(), cur)?, &self.limits)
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

    fn data_item(&self, ordinal: u32, cur: &mut Cursor) -> Result<DataItem, WireError> {
        Data::decode(self.key(Section::DataKeys, ordinal)?, self.item(Section::Data, ordinal, cur)?, &self.limits)
    }

    fn data_image(&self, DataItem { mut data, image }: DataItem, cur: &mut Cursor) -> Result<Data, WireError> {
        if let Some(at) = image { data.init.put(self.stream(Section::DataImage, at, data.size, cur)?)?; }
        data.check()?;
        Ok(data)
    }

    pub fn app_count(&self) -> u32 { self.header.count(Section::Apps) }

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
                for i in 0..blocks { same = same && plain.block(section, i as usize) == Some(self.load(section, i, &mut cur)?); }
                same = same && (blocks == 0 || Some(self.end(section, blocks - 1)?) == row.len.checked_sub(blocks * 8));
            }
            require(same, section.name())?;
        }
        Ok(model)
    }
}
