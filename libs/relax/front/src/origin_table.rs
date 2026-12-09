//! Position side tables of a parsed file (macro expansion regions, fragment and macro-body
//! origins, token provenance) in one compact encoding.
//!
//! A table is a list of rows sorted by a `u32` key (the row's position). Rows are stored in
//! blocks of 64: a fixed-width block index (first key, byte offset) for the binary search, then
//! per row the key (delta from the previous row; the first row of a block takes it from the
//! index) and the other fields relative to the previous row, as LEB128 varints (one byte for
//! the common small value). The parser works on plain `Vec`s of rows while it appends (it
//! reads them at random); a finished table is encoded once and the same bytes are what the
//! image stores and maps. Cold (just encoded) and warm (mapped) tables are the same type.
//!
//! Layout (little endian): `n: u32`, `flags: u32` (bit 0: keys non-decreasing, bit 1: keys
//! strictly increasing), `ceil(n / 64)` index entries of `(first key: u32, offset: u32)`, then
//! the row stream. An empty table has no bytes at all. Searches by key are exact for sorted
//! tables; a table that is not sorted answers every search the way `slice::partition_point` /
//! `binary_search_by_key` would over the plain rows (step for step, by random access).
use crate::arena::Arena;
use crate::source::{SourceSpan, TokenOrigin};
use std::cmp::Ordering;
use std::marker::PhantomData;

pub const BLOCK: usize = 64;
const HEAD: usize = 8;
const SORTED: u32 = 1;
const STRICT: u32 = 2;
/// Bit 2 of `flags`: rows are stored in independent LZ4-compressed chunks of `CHUNK_ROWS`
/// (512 rows = 8 blocks), keeping `Table<K>` mapped on disk with zero permanent heap RSS.
const LZ4_CHUNKS: u32 = 4;
const CHUNK_BLOCKS: usize = 8;
const CHUNK_ROWS: usize = BLOCK * CHUNK_BLOCKS;
const CHUNK_DIR_ENTRY: usize = 12;
const CHUNK_RAW_BIT: u32 = 1 << 31;

#[inline]
fn read_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

#[inline]
fn chunk_block_index(buf: &[u8], b: usize) -> (u32, usize) {
    let at = b * 8;
    (read_u32(buf, at), read_u32(buf, at + 4) as usize)
}

#[inline]
fn zz(v: u32) -> u64 { (((v as i32) << 1) ^ ((v as i32) >> 31)) as u32 as u64 }
#[inline]
fn unzz(v: u64) -> u32 { let v = v as u32; (v >> 1) ^ (v & 1).wrapping_neg() }

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// A cursor over a row stream. Reads are bounds checked: a damaged table panics, it does not
/// read out of bounds.
pub struct Cur<'a> { b: &'a [u8], i: usize }

impl Cur<'_> {
    #[inline]
    fn varint(&mut self) -> u64 {
        let b = self.b[self.i];
        self.i += 1;
        if b < 0x80 { return b as u64; }
        self.varint_more(b)
    }
    #[cold]
    fn varint_more(&mut self, first: u8) -> u64 {
        let mut v = (first & 0x7f) as u64;
        let mut shift = 7;
        loop {
            let b = self.b[self.i];
            self.i += 1;
            v |= ((b & 0x7f) as u64) << shift;
            if b < 0x80 { return v; }
            shift += 7;
            assert!(shift < 64, "damaged position table");
        }
    }
    #[inline]
    fn u32(&mut self) -> u32 { self.varint() as u32 }
}

/// The row shape of one kind of table.
pub trait Kind: 'static {
    type Item: Copy + PartialEq + std::fmt::Debug + Default + Send + Sync + 'static;
    /// Whether large tables of this kind use chunked LZ4 compression. Small, hot expansion
    /// tables (`Regions`, `Rules`) stay uncompressed for direct O(1) lookups.
    const COMPRESS: bool = true;
    fn key(row: &Self::Item) -> u32;
    /// The row relative to the previous one (a zero row at a block start, where `first` is
    /// set and the key comes from the block index). `sorted`: the table's keys never decrease.
    fn put(prev: &Self::Item, cur: &Self::Item, first: bool, sorted: bool, out: &mut Vec<u8>);
    fn get(prev: &Self::Item, first_key: Option<u32>, sorted: bool, r: &mut Cur) -> Self::Item;
}

#[inline]
fn put_key(prev: u32, key: u32, sorted: bool, out: &mut Vec<u8>) {
    put_varint(out, if sorted { key.wrapping_sub(prev) as u64 } else { zz(key.wrapping_sub(prev)) });
}

#[inline]
fn get_key(prev: u32, sorted: bool, r: &mut Cur) -> u32 {
    prev.wrapping_add(if sorted { r.varint() as u32 } else { unzz(r.varint()) })
}

/// `(lo, hi, call)`-shaped rows keyed by `lo` (`exp_map`: an expansion's text range and its call
/// site).
pub struct Regions;
/// `rules_exp`: a macro_rules expansion's range, its definition position (u32::MAX: another
/// file's) and the edition of its definition (rustc ExpnData::edition, hygiene.rs).
pub struct Rules;
/// `(position, origin, length)` rows keyed by position (`tok_origin`, `body_origin`).
pub struct Maps;
/// A token's whole authored span (`token_origins`), keyed by `lo`.
pub struct Origins;

impl Kind for Regions {
    type Item = (u32, u32, u32);
    const COMPRESS: bool = false;
    #[inline]
    fn key(r: &Self::Item) -> u32 { r.0 }
    fn put(prev: &Self::Item, c: &Self::Item, first: bool, sorted: bool, out: &mut Vec<u8>) {
        if !first { put_key(prev.0, c.0, sorted, out); }
        put_varint(out, zz(c.1.wrapping_sub(c.0)));
        put_varint(out, zz(c.2.wrapping_sub(prev.2)));
    }
    #[inline]
    fn get(prev: &Self::Item, first_key: Option<u32>, sorted: bool, r: &mut Cur) -> Self::Item {
        let key = match first_key { Some(k) => k, None => get_key(prev.0, sorted, r) };
        let hi = key.wrapping_add(unzz(r.varint()));
        let call = prev.2.wrapping_add(unzz(r.varint()));
        (key, hi, call)
    }
}

impl Kind for Rules {
    type Item = (u32, u32, u32, u16);
    const COMPRESS: bool = false;
    #[inline]
    fn key(r: &Self::Item) -> u32 { r.0 }
    fn put(prev: &Self::Item, c: &Self::Item, first: bool, sorted: bool, out: &mut Vec<u8>) {
        if !first { put_key(prev.0, c.0, sorted, out); }
        put_varint(out, zz(c.1.wrapping_sub(c.0)));
        put_varint(out, zz(c.2.wrapping_sub(prev.2)));
        put_varint(out, zz((c.3 as u32).wrapping_sub(prev.3 as u32)));
    }
    #[inline]
    fn get(prev: &Self::Item, first_key: Option<u32>, sorted: bool, r: &mut Cur) -> Self::Item {
        let key = match first_key { Some(k) => k, None => get_key(prev.0, sorted, r) };
        let hi = key.wrapping_add(unzz(r.varint()));
        let def = prev.2.wrapping_add(unzz(r.varint()));
        let edition = (prev.3 as u32).wrapping_add(unzz(r.varint())) as u16;
        (key, hi, def, edition)
    }
}

impl Kind for Maps {
    type Item = (u32, u32, u32);
    #[inline]
    fn key(r: &Self::Item) -> u32 { r.0 }
    fn put(prev: &Self::Item, c: &Self::Item, first: bool, sorted: bool, out: &mut Vec<u8>) {
        if !first { put_key(prev.0, c.0, sorted, out); }
        put_varint(out, zz(c.1.wrapping_sub(prev.1)));
        put_varint(out, c.2 as u64);
    }
    #[inline]
    fn get(prev: &Self::Item, first_key: Option<u32>, sorted: bool, r: &mut Cur) -> Self::Item {
        let key = match first_key { Some(k) => k, None => get_key(prev.0, sorted, r) };
        let origin = prev.1.wrapping_add(unzz(r.varint()));
        (key, origin, r.u32())
    }
}

impl Kind for Origins {
    type Item = TokenOrigin;
    #[inline]
    fn key(r: &Self::Item) -> u32 { r.lo }
    /// head = len << 4 | adjacent (lo is the previous row's hi) << 3 | span length equals the
    /// token's << 2 | same authored span as the previous row << 1 | file changed; then, only
    /// when set: the gap, the file, the span's start delta, the span length difference.
    fn put(prev: &Self::Item, c: &Self::Item, first: bool, _sorted: bool, out: &mut Vec<u8>) {
        let len = c.hi.wrapping_sub(c.lo);
        let gap = c.lo.wrapping_sub(prev.hi);
        let adjacent = first || gap == 0;
        let same = c.source == prev.source;
        let slen = c.source.hi.wrapping_sub(c.source.lo);
        let flat = !same && slen == len;
        let file = !same && c.source.file != prev.source.file;
        put_varint(out, (len as u64) << 4 | (adjacent as u64) << 3 | (flat as u64) << 2 | (same as u64) << 1 | file as u64);
        if !adjacent { put_varint(out, zz(gap)); }
        if file { put_varint(out, c.source.file as u64); }
        if !same {
            put_varint(out, zz(c.source.lo.wrapping_sub(prev.source.lo)));
            if !flat { put_varint(out, zz(slen.wrapping_sub(len))); }
        }
    }
    #[inline]
    fn get(prev: &Self::Item, first_key: Option<u32>, _sorted: bool, r: &mut Cur) -> Self::Item {
        let head = r.varint();
        let len = (head >> 4) as u32;
        let lo = match first_key {
            Some(k) => k,
            None if head & 8 != 0 => prev.hi,
            None => prev.hi.wrapping_add(unzz(r.varint())),
        };
        if head & 2 != 0 {
            return TokenOrigin { lo, hi: lo.wrapping_add(len), source: prev.source };
        }
        let file = if head & 1 != 0 { r.u32() } else { prev.source.file };
        let slo = prev.source.lo.wrapping_add(unzz(r.varint()));
        let slen = if head & 4 != 0 { len } else { len.wrapping_add(unzz(r.varint())) };
        TokenOrigin { lo, hi: lo.wrapping_add(len), source: SourceSpan { file, lo: slo, hi: slo.wrapping_add(slen) } }
    }
}

pub struct Table<K: Kind> {
    bytes: Arena<u8>,
    _kind: PhantomData<fn() -> K>,
}

impl<K: Kind> Default for Table<K> {
    fn default() -> Self { Self { bytes: Arena::Owned(Vec::new()), _kind: PhantomData } }
}

impl<K: Kind> Clone for Table<K> {
    fn clone(&self) -> Self { Self { bytes: self.bytes.clone(), _kind: PhantomData } }
}

impl<K: Kind> PartialEq for Table<K> {
    /// The encoding is a function of the rows.
    fn eq(&self, other: &Self) -> bool { self.bytes[..] == other.bytes[..] }
}

impl<K: Kind> std::fmt::Debug for Table<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.debug_list().entries(self.iter()).finish() }
}

impl<K: Kind> Table<K> {
    /// Encodes `rows`, exactly sized. Tables of at least 256 rows and 1 KiB use independent
    /// 1024-row LZ4 chunks when that saves at least 12.5%, keeping zero permanent heap on restore.
    pub fn from_rows(rows: &[K::Item]) -> Self {
        if rows.is_empty() { return Self::default(); }
        let n = rows.len();
        let sorted = rows.windows(2).all(|w| K::key(&w[0]) <= K::key(&w[1]));
        let strict = rows.windows(2).all(|w| K::key(&w[0]) < K::key(&w[1]));
        let base_flags = if sorted { SORTED } else { 0 } | if strict { STRICT } else { 0 };
        if !K::COMPRESS || n < 256 {
            let nb = n.div_ceil(BLOCK);
            let mut index: Vec<(u32, u32)> = Vec::with_capacity(nb);
            let mut stream: Vec<u8> = Vec::with_capacity(n * 3);
            let mut prev = K::Item::default();
            for (i, row) in rows.iter().enumerate() {
                let key = K::key(row);
                let first = i % BLOCK == 0;
                if first {
                    index.push((key, stream.len() as u32));
                    prev = K::Item::default();
                }
                K::put(&prev, row, first, sorted, &mut stream);
                prev = *row;
            }
            let mut out = Vec::with_capacity(HEAD + nb * 8 + stream.len());
            out.extend_from_slice(&(n as u32).to_le_bytes());
            out.extend_from_slice(&base_flags.to_le_bytes());
            for (k, o) in index {
                out.extend_from_slice(&k.to_le_bytes());
                out.extend_from_slice(&o.to_le_bytes());
            }
            out.extend_from_slice(&stream);
            return Self { bytes: Arena::Owned(out), _kind: PhantomData };
        }

        let nc = n.div_ceil(CHUNK_ROWS);
        let nb_total = n.div_ceil(BLOCK);
        let mut raw_chunks: Vec<(u32, usize, Vec<u8>)> = Vec::with_capacity(nc);
        let mut total_stream_len = 0usize;
        for c in 0..nc {
            let start = c * CHUNK_ROWS;
            let end = (start + CHUNK_ROWS).min(n);
            let slice = &rows[start..end];
            let nb_c = slice.len().div_ceil(BLOCK);
            let mut local_index: Vec<(u32, u32)> = Vec::with_capacity(nb_c);
            let mut local_stream: Vec<u8> = Vec::with_capacity(slice.len() * 3);
            let mut prev = K::Item::default();
            for (j, row) in slice.iter().enumerate() {
                let key = K::key(row);
                let first = j % BLOCK == 0;
                if first {
                    local_index.push((key, local_stream.len() as u32));
                    prev = K::Item::default();
                }
                K::put(&prev, row, first, sorted, &mut local_stream);
                prev = *row;
            }
            total_stream_len += local_stream.len();
            let first_key = local_index[0].0;
            let mut buf = Vec::with_capacity(nb_c * 8 + local_stream.len());
            for (k, o) in local_index {
                buf.extend_from_slice(&k.to_le_bytes());
                buf.extend_from_slice(&o.to_le_bytes());
            }
            buf.extend_from_slice(&local_stream);
            raw_chunks.push((first_key, nb_c, buf));
        }

        let raw_total = HEAD + nb_total * 8 + total_stream_len;
        if raw_total >= 1024 {
            let mut dir: Vec<(u32, u32, u32)> = Vec::with_capacity(nc);
            let mut payload: Vec<u8> = Vec::with_capacity(raw_total / 2);
            for (first_key, _, raw) in &raw_chunks {
                let comp_off = u32::try_from(payload.len()).expect("position table size");
                let raw_len = u32::try_from(raw.len()).expect("position chunk size");
                debug_assert!(raw_len < CHUNK_RAW_BIT);
                let comp = crate::lz4::compress_block(raw);
                if comp.len() < raw.len() {
                    payload.extend_from_slice(&comp);
                    dir.push((*first_key, comp_off, raw_len));
                } else {
                    payload.extend_from_slice(raw);
                    dir.push((*first_key, comp_off, raw_len | CHUNK_RAW_BIT));
                }
            }
            let comp_total = HEAD + nc * CHUNK_DIR_ENTRY + 4 + payload.len();
            if comp_total < raw_total - raw_total / 8 {
                let mut out = Vec::with_capacity(comp_total);
                out.extend_from_slice(&(n as u32).to_le_bytes());
                out.extend_from_slice(&(base_flags | LZ4_CHUNKS).to_le_bytes());
                for (fk, off, rlf) in dir {
                    out.extend_from_slice(&fk.to_le_bytes());
                    out.extend_from_slice(&off.to_le_bytes());
                    out.extend_from_slice(&rlf.to_le_bytes());
                }
                let end_off = u32::try_from(payload.len()).expect("position table size");
                out.extend_from_slice(&end_off.to_le_bytes());
                out.extend_from_slice(&payload);
                return Self { bytes: Arena::Owned(out), _kind: PhantomData };
            }
        }

        // Fall back to plain uncompressed table without re-encoding rows.
        let mut out = Vec::with_capacity(raw_total);
        out.extend_from_slice(&(n as u32).to_le_bytes());
        out.extend_from_slice(&base_flags.to_le_bytes());
        let mut stream_base = 0u32;
        for (_, nb_c, raw) in &raw_chunks {
            for b in 0..*nb_c {
                let (fk, local_off) = chunk_block_index(raw, b);
                out.extend_from_slice(&fk.to_le_bytes());
                out.extend_from_slice(&(stream_base + local_off as u32).to_le_bytes());
            }
            stream_base += (raw.len() - nb_c * 8) as u32;
        }
        for (_, nb_c, raw) in &raw_chunks {
            out.extend_from_slice(&raw[nb_c * 8..]);
        }
        Self { bytes: Arena::Owned(out), _kind: PhantomData }
    }

    /// A table stored in a mapped image (checked for the shape the readers rely on).
    pub fn mapped(bytes: &'static [u8]) -> Option<Self> {
        if !bytes.is_empty() {
            if bytes.len() < HEAD { return None; }
            let n = u32::from_le_bytes(bytes[0..4].try_into().ok()?) as usize;
            let flags = u32::from_le_bytes(bytes[4..8].try_into().ok()?) ;
            if n == 0 || flags & !(SORTED | STRICT | LZ4_CHUNKS) != 0 { return None; }
            if flags & LZ4_CHUNKS == 0 {
                let nb = n.div_ceil(BLOCK);
                if bytes.len() < HEAD + nb * 8 { return None; }
                let stream = bytes.len() - HEAD - nb * 8;
                let last = u32::from_le_bytes(bytes[HEAD + (nb - 1) * 8 + 4..HEAD + nb * 8].try_into().ok()?) as usize;
                if last > stream { return None; }
            } else {
                let nc = n.div_ceil(CHUNK_ROWS);
                let dir_end = HEAD.checked_add(nc.checked_mul(CHUNK_DIR_ENTRY)?)?.checked_add(4)?;
                if bytes.len() < dir_end { return None; }
                let payload_len = bytes.len() - dir_end;
                let comp_off_at = |c: usize| -> usize {
                    if c == nc {
                        read_u32(bytes, HEAD + nc * CHUNK_DIR_ENTRY) as usize
                    } else {
                        read_u32(bytes, HEAD + c * CHUNK_DIR_ENTRY + 4) as usize
                    }
                };
                if comp_off_at(0) != 0 || comp_off_at(nc) != payload_len { return None; }
                for c in 0..nc {
                    let off = comp_off_at(c);
                    let next = comp_off_at(c + 1);
                    if off > next || next > payload_len { return None; }
                    let rlf = read_u32(bytes, HEAD + c * CHUNK_DIR_ENTRY + 8);
                    let raw_len = (rlf & !CHUNK_RAW_BIT) as usize;
                    let is_raw = rlf & CHUNK_RAW_BIT != 0;
                    let rows_c = ((c + 1) * CHUNK_ROWS).min(n) - c * CHUNK_ROWS;
                    let nb_c = rows_c.div_ceil(BLOCK);
                    if raw_len < nb_c * 8 { return None; }
                    let comp_len = next - off;
                    if is_raw {
                        if comp_len != raw_len { return None; }
                    } else if comp_len == 0 || raw_len > comp_len.saturating_mul(255) {
                        return None;
                    }
                }
            }
        }
        Some(Self::mapped_from_dir(bytes))
    }

    /// The collected directory was recorded after `mapped` checked this exact
    /// immutable section. Header and index pages stay cold until a table lookup.
    pub fn mapped_from_dir(bytes: &'static [u8]) -> Self {
        Self { bytes: Arena::Mapped(bytes), _kind: PhantomData }
    }

    pub fn bytes(&self) -> &[u8] { &self.bytes }
    pub fn heap_bytes(&self) -> usize { self.bytes.heap_bytes() }
    pub fn is_mapped(&self) -> bool { self.bytes.is_mapped() }
    pub fn shrink_to_fit(&mut self) { self.bytes.shrink_to_fit() }

    #[inline]
    pub fn len(&self) -> usize {
        match self.bytes.get(0..4) {
            Some(b) => u32::from_le_bytes(b.try_into().unwrap()) as usize,
            None => 0,
        }
    }
    #[inline]
    pub fn is_empty(&self) -> bool { self.bytes.is_empty() }
    #[inline]
    fn flags(&self) -> u32 { if self.bytes.is_empty() { SORTED | STRICT } else { read_u32(&self.bytes, 4) } }
    #[inline]
    fn compressed(&self) -> bool { self.flags() & LZ4_CHUNKS != 0 }
    /// Keys never decrease (an empty table is sorted).
    pub fn sorted(&self) -> bool { self.flags() & SORTED != 0 }
    /// Keys strictly increase.
    pub fn strict(&self) -> bool { self.flags() & STRICT != 0 }
    #[inline]
    fn blocks(&self) -> usize { self.len().div_ceil(BLOCK) }
    #[inline]
    fn chunks(&self) -> usize { self.len().div_ceil(CHUNK_ROWS) }
    #[inline]
    fn chunk_rows(&self, c: usize) -> usize { ((c + 1) * CHUNK_ROWS).min(self.len()) - c * CHUNK_ROWS }
    #[inline]
    fn chunk_blocks(&self, c: usize) -> usize { self.chunk_rows(c).div_ceil(BLOCK) }
    #[inline]
    fn chunk_first_key(&self, c: usize) -> u32 { read_u32(&self.bytes, HEAD + c * CHUNK_DIR_ENTRY) }
    #[inline]
    fn chunk_comp_off(&self, c: usize) -> usize {
        let nc = self.chunks();
        if c == nc {
            read_u32(&self.bytes, HEAD + nc * CHUNK_DIR_ENTRY) as usize
        } else {
            read_u32(&self.bytes, HEAD + c * CHUNK_DIR_ENTRY + 4) as usize
        }
    }
    #[inline]
    fn chunk_raw_flag(&self, c: usize) -> u32 { read_u32(&self.bytes, HEAD + c * CHUNK_DIR_ENTRY + 8) }
    #[inline]
    fn payload_base(&self) -> usize { HEAD + self.chunks() * CHUNK_DIR_ENTRY + 4 }
    fn decompress_chunk(&self, c: usize, dst: &mut Vec<u8>) {
        let base = self.payload_base();
        let off = self.chunk_comp_off(c);
        let next = self.chunk_comp_off(c + 1);
        let rlf = self.chunk_raw_flag(c);
        let raw_len = (rlf & !CHUNK_RAW_BIT) as usize;
        let src = &self.bytes[base + off..base + next];
        if rlf & CHUNK_RAW_BIT != 0 {
            dst.clear();
            dst.extend_from_slice(src);
        } else {
            assert!(crate::lz4::decompress_block_into(src, dst, raw_len), "damaged compressed position table");
        }
    }
    #[inline]
    fn index(&self, b: usize) -> (u32, usize) {
        let at = HEAD + b * 8;
        (read_u32(&self.bytes, at), read_u32(&self.bytes, at + 4) as usize)
    }
    #[inline]
    fn stream_at(&self, off: usize) -> usize { HEAD + self.blocks() * 8 + off }

    pub fn iter(&self) -> Iter<'_, K> { self.iter_from(0) }

    /// The rows from row `i` on.
    pub fn iter_from(&self, i: usize) -> Iter<'_, K> {
        let n = self.len();
        let mut it = Iter { t: self, next: 0, n, sorted: self.sorted(), cur_pos: 0, chunk: usize::MAX, chunk_buf: Vec::new(), prev: K::Item::default() };
        if i >= n { it.next = n; return it; }
        let b = i / BLOCK;
        it.next = b * BLOCK;
        if self.compressed() {
            let c = i / CHUNK_ROWS;
            self.decompress_chunk(c, &mut it.chunk_buf);
            it.chunk = c;
            let nb_c = self.chunk_blocks(c);
            it.cur_pos = nb_c * 8 + chunk_block_index(&it.chunk_buf, b % CHUNK_BLOCKS).1;
        } else {
            it.cur_pos = self.stream_at(self.index(b).1);
        }
        for _ in it.next..i { it.next(); }
        it
    }

    /// The rows from the last to the first.
    pub fn iter_rev(&self) -> RevIter<'_, K> {
        RevIter { t: self, block: self.blocks(), chunk: usize::MAX, chunk_buf: Vec::new(), buf: Vec::new() }
    }

    pub fn get(&self, i: usize) -> Option<K::Item> {
        if i >= self.len() { return None; }
        self.iter_from(i).next()
    }

    pub fn last(&self) -> Option<K::Item> {
        let n = self.len();
        if n == 0 { None } else { self.iter_from(n - 1).next() }
    }

    /// The last row whose key is at most `key` and its index. For a sorted table (callers check
    /// `sorted()`): the block search finds the block, a scan of at most 64 rows the row.
    pub fn floor(&self, key: u32) -> Option<(usize, K::Item)> {
        if self.is_empty() { return None; }
        if !self.compressed() {
            let nb = self.blocks();
            let (mut lo, mut hi) = (0, nb);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if self.index(mid).0 <= key { lo = mid + 1 } else { hi = mid }
            }
            let b = lo.checked_sub(1)?;
            let mut it = self.iter_from(b * BLOCK);
            let end = ((b + 1) * BLOCK).min(self.len());
            let mut found = None;
            for i in b * BLOCK..end {
                let row = it.next().unwrap();
                if K::key(&row) > key { break; }
                found = Some((i, row));
            }
            return found;
        }
        let nc = self.chunks();
        let (mut lo, mut hi) = (0, nc);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.chunk_first_key(mid) <= key { lo = mid + 1 } else { hi = mid }
        }
        let c = lo.checked_sub(1)?;
        let nb_c = self.chunk_blocks(c);
        let search_chunk = |buf: &[u8]| -> Option<(usize, K::Item)> {
            let (mut lo, mut hi) = (0, nb_c);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if chunk_block_index(buf, mid).0 <= key { lo = mid + 1 } else { hi = mid }
            }
            let b_in_c = lo.checked_sub(1)?;
            let (first_key, local_off) = chunk_block_index(buf, b_in_c);
            let start = c * CHUNK_ROWS + b_in_c * BLOCK;
            let end = (start + BLOCK).min(self.len());
            let mut cur = Cur { b: buf, i: nb_c * 8 + local_off };
            let mut prev = K::Item::default();
            let sorted = self.sorted();
            let mut found = None;
            for i in start..end {
                let fk = if i == start { Some(first_key) } else { None };
                let row = K::get(&prev, fk, sorted, &mut cur);
                prev = row;
                if K::key(&row) > key { break; }
                found = Some((i, row));
            }
            found
        };
        let base = self.payload_base();
        let off = self.chunk_comp_off(c);
        let next = self.chunk_comp_off(c + 1);
        let rlf = self.chunk_raw_flag(c);
        let raw_len = (rlf & !CHUNK_RAW_BIT) as usize;
        let src = &self.bytes[base + off..base + next];
        if rlf & CHUNK_RAW_BIT != 0 {
            return search_chunk(src);
        }
        // Avoid heap allocation on random lookups for typical <=4 KiB chunks.
        if raw_len <= 4096 {
            let mut stack = [std::mem::MaybeUninit::<u8>::uninit(); 4096];
            let buf = crate::lz4::decompress_block_uninit(src, &mut stack[..raw_len])
                .expect("damaged compressed position table");
            return search_chunk(buf);
        }
        let mut buf = Vec::new();
        assert!(crate::lz4::decompress_block_into(src, &mut buf, raw_len), "damaged compressed position table");
        search_chunk(&buf)
    }
}

impl<K: Kind> Table<K> {
    /// How many rows have a key of at most `key` (a sorted table).
    pub fn count_le(&self, key: u32) -> usize { self.floor(key).map_or(0, |(i, _)| i + 1) }
}

impl Table<Origins> {
    /// The table with every non-zero source file id replaced.
    pub fn remap_files(&self, mut f: impl FnMut(u32) -> u32) -> Self {
        let rows: Vec<TokenOrigin> = self.iter().map(|mut o| { if o.source.file != 0 { o.source.file = f(o.source.file); } o }).collect();
        Self::from_rows(&rows)
    }
}

pub struct Iter<'a, K: Kind> {
    t: &'a Table<K>,
    next: usize,
    n: usize,
    sorted: bool,
    cur_pos: usize,
    chunk: usize,
    chunk_buf: Vec<u8>,
    prev: K::Item,
}

impl<K: Kind> Iter<'_, K> {
    /// For a compressed table: seek to the last block in chunk `c` whose first key is `<= key`,
    /// reusing `self.chunk_buf`.
    fn seek_in_chunk(&mut self, c: usize, key: u32) {
        if self.chunk != c {
            self.t.decompress_chunk(c, &mut self.chunk_buf);
            self.chunk = c;
        }
        let nb_c = self.t.chunk_blocks(c);
        let (mut lo, mut hi) = (0, nb_c);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if chunk_block_index(&self.chunk_buf, mid).0 <= key { lo = mid + 1 } else { hi = mid }
        }
        let b_in_c = lo.saturating_sub(1);
        self.next = c * CHUNK_ROWS + b_in_c * BLOCK;
        self.cur_pos = nb_c * 8 + chunk_block_index(&self.chunk_buf, b_in_c).1;
    }

    /// For a compressed table: if a later block in the already-loaded chunk starts at `<= key`,
    /// jump to the last such block and return true.
    fn skip_blocks_in_chunk(&mut self, cur_row: usize, key: u32) -> bool {
        let c = cur_row / CHUNK_ROWS;
        if self.chunk != c { return false; }
        let nb_c = self.t.chunk_blocks(c);
        let (mut lo, mut hi) = ((cur_row % CHUNK_ROWS) / BLOCK + 1, nb_c);
        if lo < hi && chunk_block_index(&self.chunk_buf, lo).0 <= key {
            while lo < hi {
                let mid = (lo + hi) / 2;
                if chunk_block_index(&self.chunk_buf, mid).0 <= key { lo = mid + 1 } else { hi = mid }
            }
            let b_in_c = lo - 1;
            self.next = c * CHUNK_ROWS + b_in_c * BLOCK;
            self.cur_pos = nb_c * 8 + chunk_block_index(&self.chunk_buf, b_in_c).1;
            return true;
        }
        false
    }
}

impl<K: Kind> Iterator for Iter<'_, K> {
    type Item = K::Item;
    #[inline]
    fn next(&mut self) -> Option<K::Item> {
        let i = self.next;
        if i >= self.n { return None; }
        let row = if !self.t.compressed() {
            let first_key = if i % BLOCK == 0 {
                self.prev = K::Item::default();
                Some(self.t.index(i / BLOCK).0)
            } else {
                None
            };
            let mut cur = Cur { b: &self.t.bytes, i: self.cur_pos };
            let r = K::get(&self.prev, first_key, self.sorted, &mut cur);
            self.cur_pos = cur.i;
            r
        } else {
            let c = i / CHUNK_ROWS;
            if c != self.chunk {
                self.t.decompress_chunk(c, &mut self.chunk_buf);
                self.chunk = c;
                let nb_c = self.t.chunk_blocks(c);
                self.cur_pos = nb_c * 8 + chunk_block_index(&self.chunk_buf, (i % CHUNK_ROWS) / BLOCK).1;
            }
            let first_key = if i % BLOCK == 0 {
                self.prev = K::Item::default();
                Some(chunk_block_index(&self.chunk_buf, (i % CHUNK_ROWS) / BLOCK).0)
            } else {
                None
            };
            let mut cur = Cur { b: &self.chunk_buf, i: self.cur_pos };
            let r = K::get(&self.prev, first_key, self.sorted, &mut cur);
            self.cur_pos = cur.i;
            r
        };
        self.prev = row;
        self.next = i + 1;
        Some(row)
    }
    fn size_hint(&self) -> (usize, Option<usize>) { let r = self.n - self.next; (r, Some(r)) }
}

pub struct RevIter<'a, K: Kind> {
    t: &'a Table<K>,
    /// blocks before this one are not loaded yet
    block: usize,
    chunk: usize,
    chunk_buf: Vec<u8>,
    /// the loaded block's remaining rows, last first at the end
    buf: Vec<K::Item>,
}

impl<K: Kind> Iterator for RevIter<'_, K> {
    type Item = K::Item;
    fn next(&mut self) -> Option<K::Item> {
        if self.buf.is_empty() {
            let b = self.block.checked_sub(1)?;
            self.block = b;
            let start = b * BLOCK;
            let end = (start + BLOCK).min(self.t.len());
            if !self.t.compressed() {
                self.buf.extend(self.t.iter_from(start).take(end - start));
            } else {
                let c = b / CHUNK_BLOCKS;
                if c != self.chunk {
                    self.t.decompress_chunk(c, &mut self.chunk_buf);
                    self.chunk = c;
                }
                let nb_c = self.t.chunk_blocks(c);
                let b_in_c = b % CHUNK_BLOCKS;
                let (fk, off) = chunk_block_index(&self.chunk_buf, b_in_c);
                let mut cur = Cur { b: &self.chunk_buf, i: nb_c * 8 + off };
                let mut prev = K::Item::default();
                let sorted = self.t.sorted();
                for j in start..end {
                    let row = K::get(&prev, if j == start { Some(fk) } else { None }, sorted, &mut cur);
                    prev = row;
                    self.buf.push(row);
                }
            }
        }
        self.buf.pop()
    }
}

/// A parser's table: a published table (a file's, read in place) followed by the rows this
/// parse appends. Reads see exactly the rows of one contiguous table.
pub struct OSeg<'a, K: Kind> {
    base: Option<&'a Table<K>>,
    own: Vec<K::Item>,
    last: Option<u32>,
    sorted: bool,
    strict: bool,
}

impl<K: Kind> Default for OSeg<'_, K> {
    fn default() -> Self { Self { base: None, own: Vec::new(), last: None, sorted: true, strict: true } }
}

impl<K: Kind> From<Vec<K::Item>> for OSeg<'_, K> {
    fn from(own: Vec<K::Item>) -> Self {
        let mut s = Self::default();
        for row in own { s.push(row); }
        s
    }
}

impl<'a, K: Kind> OSeg<'a, K> {
    /// Continues `base`: pushes append past its end.
    pub fn on(base: &'a Table<K>) -> Self {
        Self { base: Some(base), own: Vec::new(), last: base.last().map(|r| K::key(&r)), sorted: base.sorted(), strict: base.strict() }
    }
    #[inline]
    pub fn len(&self) -> usize { self.base.map_or(0, |b| b.len()) + self.own.len() }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    pub fn push(&mut self, row: K::Item) {
        let key = K::key(&row);
        if let Some(last) = self.last {
            self.sorted &= last <= key;
            self.strict &= last < key;
        }
        self.last = Some(key);
        self.own.push(row);
    }
    pub fn clear(&mut self) { *self = Self::default(); }
    /// What this parse appended (the whole table when it continues nothing).
    pub fn own(&self) -> &[K::Item] { &self.own }
    pub fn into_own(self) -> Vec<K::Item> { self.own }
    pub fn view(&self) -> OSegRef<'_, K> { OSegRef { base: self.base, own: &self.own, sorted: self.sorted, strict: self.strict } }
    pub fn get(&self, i: usize) -> Option<K::Item> { self.view().get(i) }
    pub fn last(&self) -> Option<K::Item> { self.own.last().copied().or_else(|| self.base.and_then(|b| b.last())) }
    pub fn iter(&self) -> impl Iterator<Item = K::Item> + '_ { self.view().iter() }
    pub fn iter_rev(&self) -> impl Iterator<Item = K::Item> + '_ { self.view().iter_rev() }
    pub fn floor(&self, key: u32) -> Option<(usize, K::Item)> { self.view().floor(key) }
}

impl<K: Kind> Extend<K::Item> for OSeg<'_, K> {
    fn extend<I: IntoIterator<Item = K::Item>>(&mut self, iter: I) { for row in iter { self.push(row); } }
}

/// A borrowed `OSeg`, or a plain table.
pub struct OSegRef<'a, K: Kind> {
    base: Option<&'a Table<K>>,
    own: &'a [K::Item],
    sorted: bool,
    strict: bool,
}

impl<K: Kind> Clone for OSegRef<'_, K> {
    fn clone(&self) -> Self { *self }
}
impl<K: Kind> Copy for OSegRef<'_, K> {}
impl<K: Kind> Default for OSegRef<'_, K> {
    fn default() -> Self { Self { base: None, own: &[], sorted: true, strict: true } }
}

impl<'a, K: Kind> From<&'a Table<K>> for OSegRef<'a, K> {
    fn from(t: &'a Table<K>) -> Self { Self { base: Some(t), own: &[], sorted: t.sorted(), strict: t.strict() } }
}

impl<'a, K: Kind> OSegRef<'a, K> {
    fn base_len(&self) -> usize { self.base.map_or(0, |b| b.len()) }
    pub fn len(&self) -> usize { self.base_len() + self.own.len() }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    pub fn get(&self, i: usize) -> Option<K::Item> {
        match i.checked_sub(self.base_len()) {
            Some(k) => self.own.get(k).copied(),
            None => self.base.and_then(|b| b.get(i)),
        }
    }
    pub fn iter(&self) -> impl Iterator<Item = K::Item> + 'a {
        self.base.into_iter().flat_map(|b| b.iter()).chain(self.own.iter().copied())
    }
    pub fn iter_rev(&self) -> impl Iterator<Item = K::Item> + 'a {
        self.own.iter().rev().copied().chain(self.base.into_iter().flat_map(|b| b.iter_rev()))
    }

    /// The last row whose key is at most `key`, and its index: what
    /// `partition_point(|x| key(x) <= key)` finds, over the table and the appended rows as one array.
    pub fn floor(&self, key: u32) -> Option<(usize, K::Item)> {
        if !self.sorted {
            let i = partition_at(self.len(), |i| K::key(&self.get(i).unwrap()), |k| k <= key);
            return i.checked_sub(1).map(|i| (i, self.get(i).unwrap()));
        }
        let nb = self.base_len();
        if self.own.is_empty() || (nb > 0 && K::key(&self.own[0]) > key) {
            return self.base.and_then(|b| b.floor(key));
        }
        let i = self.own.partition_point(|x| K::key(x) <= key);
        i.checked_sub(1).map(|i| (nb + i, self.own[i]))
    }

    /// `floor` for keys asked in rising order (FloorCursor).
    pub fn floor_cursor(self) -> FloorCursor<'a, K> {
        let mut c = FloorCursor { seg: self, base: self.base.map(|b| b.iter()), i: 0, key: 0, at: None, next: None };
        c.next = c.read();
        c
    }

    /// The row `slice::binary_search_by_key(&key, ..)` lands on, as the origin lookups use it:
    /// the matching row, else the one before the insertion point.
    pub fn floor_exact(&self, key: u32) -> Option<(usize, K::Item)> {
        if self.strict { return self.floor(key); }
        let r = binary_search_at(self.len(), |i| K::key(&self.get(i).unwrap()).cmp(&key));
        let i = match r { Ok(i) => i, Err(i) => i.checked_sub(1)? };
        Some((i, self.get(i).unwrap()))
    }
}

/// `OSegRef::floor` for a run of lookups whose keys rise (the tokens of a file in order): it walks
/// on from the last answer, decoding each row once, where each `floor` searches the blocks and
/// decodes up to a block of rows again. Keys far ahead skip whole blocks. A key behind the last
/// one, and a table whose keys do not rise, are answered by `floor` itself: the answers are
/// `floor`'s for any keys.
pub struct FloorCursor<'a, K: Kind> {
    seg: OSegRef<'a, K>,
    /// the base's rows from row `i + 1` on (while `next` is a base row)
    base: Option<Iter<'a, K>>,
    /// the index of `next`
    i: usize,
    /// the highest key walked to, and the last row at most it
    key: u32,
    at: Option<(usize, K::Item)>,
    next: Option<K::Item>,
}

impl<K: Kind> FloorCursor<'_, K> {
    /// Row `i`, the base's read in order.
    fn read(&mut self) -> Option<K::Item> {
        match self.i.checked_sub(self.seg.base_len()) {
            Some(k) => self.seg.own.get(k).copied(),
            None => self.base.as_mut().and_then(Iterator::next),
        }
    }

    /// The last row whose key is at most `key`, and its index (`OSegRef::floor`).
    pub fn floor(&mut self, key: u32) -> Option<(usize, K::Item)> {
        if !self.seg.sorted || key < self.key { return self.seg.floor(key); }
        self.key = key;
        // a later block (or chunk) starts at or before `key`: walk on from the last such block
        if let Some(base) = self.seg.base {
            if self.i < base.len() {
                if !base.compressed() {
                    let (mut lo, mut hi) = (self.i / BLOCK + 1, base.blocks());
                    if lo < hi && base.index(lo).0 <= key {
                        while lo < hi {
                            let mid = (lo + hi) / 2;
                            if base.index(mid).0 <= key { lo = mid + 1 } else { hi = mid }
                        }
                        self.i = (lo - 1) * BLOCK;
                        self.base = Some(base.iter_from(self.i));
                        self.next = self.read();
                    }
                } else {
                    let (mut lo, mut hi) = (self.i / CHUNK_ROWS + 1, base.chunks());
                    if lo < hi && base.chunk_first_key(lo) <= key {
                        while lo < hi {
                            let mid = (lo + hi) / 2;
                            if base.chunk_first_key(mid) <= key { lo = mid + 1 } else { hi = mid }
                        }
                        let c = lo - 1;
                        let it = self.base.get_or_insert_with(|| base.iter_from(c * CHUNK_ROWS));
                        it.seek_in_chunk(c, key);
                        self.i = it.next;
                        self.next = self.read();
                    } else if let Some(it) = self.base.as_mut() {
                        if it.skip_blocks_in_chunk(self.i, key) {
                            self.i = it.next;
                            self.next = self.read();
                        }
                    }
                }
            }
        }
        while let Some(row) = self.next.filter(|row| K::key(row) <= key) {
            self.at = Some((self.i, row));
            self.i += 1;
            self.next = self.read();
        }
        self.at
    }
}

/// slice::binary_search_by over `0..len`, step for step as std does it (an array that is not
/// sorted answers as the std search would).
fn binary_search_at(len: usize, mut f: impl FnMut(usize) -> Ordering) -> Result<usize, usize> {
    let mut size = len;
    if size == 0 {
        return Err(0);
    }
    let mut base = 0usize;
    while size > 1 {
        let half = size / 2;
        let mid = base + half;
        let cmp = f(mid);
        base = if cmp == Ordering::Greater { base } else { mid };
        size -= half;
    }
    let cmp = f(base);
    if cmp == Ordering::Equal { Ok(base) } else { Err(base + (cmp == Ordering::Less) as usize) }
}

/// slice::partition_point over the keys of `0..len`, step for step.
fn partition_at(len: usize, key: impl Fn(usize) -> u32, mut pred: impl FnMut(u32) -> bool) -> usize {
    binary_search_at(len, |i| if pred(key(i)) { Ordering::Less } else { Ordering::Greater }).unwrap_or_else(|i| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 16) as u32
        }
    }

    fn regions(rng: &mut Rng, n: usize, sorted: bool) -> Vec<(u32, u32, u32)> {
        let mut key = 0u32;
        (0..n).map(|_| {
            if sorted { key += rng.next() % 40 + (rng.next() % 3 == 0) as u32 * 100_000; } else { key = rng.next() % 5000; }
            (key, key.wrapping_add(rng.next() % 50), if rng.next() % 4 == 0 { u32::MAX } else { rng.next() % 9000 })
        }).collect()
    }

    fn origins(rng: &mut Rng, n: usize, sorted: bool) -> Vec<TokenOrigin> {
        let mut lo = 0u32;
        (0..n).map(|_| {
            if sorted { lo += rng.next() % 6; } else { lo = rng.next() % 5000; }
            let len = rng.next() % 12;
            let slo = rng.next() % 100_000;
            TokenOrigin { lo, hi: lo + len, source: SourceSpan { file: rng.next() % 3, lo: slo, hi: slo + rng.next() % 12 } }
        }).collect()
    }

    fn check_roundtrip<K: Kind>(rows: &[K::Item]) -> Table<K> {
        let t = Table::<K>::from_rows(rows);
        assert_eq!(t.len(), rows.len());
        assert_eq!(t.iter().collect::<Vec<_>>(), rows);
        assert_eq!(t.iter_rev().collect::<Vec<_>>(), rows.iter().rev().copied().collect::<Vec<_>>());
        for i in [0, 1, 63, 64, 65, 127, 128, 500].into_iter().chain(rows.len().checked_sub(1)) {
            assert_eq!(t.get(i), rows.get(i).copied());
            assert_eq!(t.iter_from(i).collect::<Vec<_>>(), rows.get(i..).unwrap_or(&[]));
        }
        assert_eq!(t.last(), rows.last().copied());
        assert_eq!(t.sorted(), rows.windows(2).all(|w| K::key(&w[0]) <= K::key(&w[1])));
        let leaked: &'static [u8] = Box::leak(t.bytes().to_vec().into_boxed_slice());
        assert!(Table::<K>::mapped(leaked).unwrap() == t);
        t
    }

    fn check_search<K: Kind>(rows: &[K::Item], upto: u32) {
        let t = check_roundtrip::<K>(rows);
        let r: OSegRef<K> = (&t).into();
        for key in 0..upto {
            let want = rows.partition_point(|x| K::key(x) <= key).checked_sub(1).map(|i| (i, rows[i]));
            assert_eq!(r.floor(key), want, "floor {key}");
            let want = match rows.binary_search_by_key(&key, |x| K::key(x)) { Ok(i) => Some(i), Err(i) => i.checked_sub(1) }.map(|i| (i, rows[i]));
            assert_eq!(r.floor_exact(key), want, "floor_exact {key}");
        }
    }

    #[test]
    fn tables_round_trip_and_search_like_slices() {
        let mut rng = Rng(0x9e3779b97f4a7c15);
        for n in [0usize, 1, 2, 63, 64, 65, 200, 1000] {
            for sorted in [true, false] {
                check_search::<Regions>(&regions(&mut rng, n, sorted), 5200);
                check_search::<Maps>(&regions(&mut rng, n, sorted), 5200);
                check_search::<Origins>(&origins(&mut rng, n, sorted), 5200);
            }
        }
        // equal keys, a zero row, extreme values
        let rows = vec![(0, 0, 0), (0, 5, 1), (5, 5, u32::MAX), (5, 0, 2), (u32::MAX, u32::MAX, u32::MAX)];
        check_search::<Regions>(&rows, 10);
        check_search::<Maps>(&rows, 10);
    }

    #[test]
    fn appended_rows_search_like_one_array() {
        let mut rng = Rng(12345);
        for (nb, no) in [(0usize, 0usize), (0, 10), (130, 0), (130, 70), (64, 64)] {
            for shuffled in [false, true] {
                let mut rows = regions(&mut rng, nb + no, !shuffled);
                if !shuffled { rows.sort(); rows.dedup_by_key(|r| r.0); }
                let nb = nb.min(rows.len());
                let base = Table::<Regions>::from_rows(&rows[..nb]);
                let mut seg = OSeg::on(&base);
                for r in &rows[nb..] { seg.push(*r); }
                assert_eq!(seg.len(), rows.len());
                assert_eq!(seg.iter().collect::<Vec<_>>(), rows);
                assert_eq!(seg.iter_rev().collect::<Vec<_>>(), rows.iter().rev().copied().collect::<Vec<_>>());
                assert_eq!(seg.last(), rows.last().copied());
                let v = seg.view();
                for key in (0..rows.last().map_or(10, |r| r.0 + 5)).step_by(7).chain(0..30) {
                    let want = rows.partition_point(|x| x.0 <= key).checked_sub(1).map(|i| (i, rows[i]));
                    assert_eq!(v.floor(key), want);
                    let want = match rows.binary_search_by_key(&key, |x| x.0) { Ok(i) => Some(i), Err(i) => i.checked_sub(1) }.map(|i| (i, rows[i]));
                    assert_eq!(v.floor_exact(key), want);
                }
            }
        }
    }

    /// A cursor's answers are `floor`'s: rising keys step by step and in leaps past whole blocks,
    /// repeated keys, keys behind the last one, over a table, appended rows and unsorted rows.
    #[test]
    fn a_floor_cursor_answers_as_floor_does() {
        let mut rng = Rng(0x5eed);
        for (nb, no) in [(0usize, 0usize), (0, 10), (1, 0), (64, 0), (65, 1), (130, 70), (1000, 0), (700, 300)] {
            for sorted in [true, false] {
                let mut rows = regions(&mut rng, nb + no, sorted);
                // (equal keys: the last of them answers)
                for i in (3..rows.len()).step_by(5) { if sorted { rows[i].0 = rows[i - 1].0; } }
                if sorted { rows.sort_by_key(|r| r.0); }
                let base = Table::<Regions>::from_rows(&rows[..nb]);
                let mut seg = OSeg::on(&base);
                for r in &rows[nb..] { seg.push(*r); }
                let v = seg.view();
                let top = rows.iter().map(|r| r.0).filter(|&k| k < u32::MAX - 10).max().unwrap_or(10) + 5;
                for step in [1u32, 7, 997, 250_000] {
                    let mut cursor = v.floor_cursor();
                    let mut key = 0u32;
                    let mut asked = 0;
                    while key <= top && asked < 6000 {
                        assert_eq!(cursor.floor(key), v.floor(key), "{nb}+{no} sorted {sorted} step {step} key {key}");
                        assert_eq!(cursor.floor(key), v.floor(key), "asked again: {key}");
                        if asked % 11 == 10 {
                            let back = rng.next() % (key + 1);
                            assert_eq!(cursor.floor(back), v.floor(back), "behind {key}: {back}");
                        }
                        key = key.saturating_add(1 + rng.next() % step);
                        asked += 1;
                    }
                    for key in [top, u32::MAX] { assert_eq!(cursor.floor(key), v.floor(key), "the end: {key}"); }
                }
            }
        }
    }

    #[test]
    fn remap_changes_only_files() {
        let mut rng = Rng(7);
        let rows = origins(&mut rng, 300, true);
        let t = Table::<Origins>::from_rows(&rows).remap_files(|f| f + 10);
        let want: Vec<_> = rows.iter().map(|o| { let mut o = *o; if o.source.file != 0 { o.source.file += 10; } o }).collect();
        assert_eq!(t.iter().collect::<Vec<_>>(), want);
    }

    #[test]
    fn chunked_lz4_tables_round_trip_search_and_validate() {
        // Repeating macro-expansion pattern spanning >3 chunks (3500 rows) forces LZ4_CHUNKS.
        let mut rows = Vec::with_capacity(3500);
        let mut lo = 100u32;
        for i in 0..3500u32 {
            let pat = i % 16;
            let len = (pat % 5) + 1;
            let slo = 10_000 + pat * 7;
            rows.push(TokenOrigin { lo, hi: lo + len, source: SourceSpan { file: (i / 1000) % 3, lo: slo, hi: slo + len } });
            lo += len + 1;
        }
        let t = Table::<Origins>::from_rows(&rows);
        assert!(t.compressed(), "macro-shaped origin table should compress into LZ4 chunks");
        assert_eq!(t.len(), rows.len());
        assert_eq!(t.iter().collect::<Vec<_>>(), rows);
        assert_eq!(t.iter_rev().collect::<Vec<_>>(), rows.iter().rev().copied().collect::<Vec<_>>());
        assert_eq!(t.last(), rows.last().copied());
        for i in [0, 1, 63, 64, 1023, 1024, 1025, 2047, 2048, 3499] {
            assert_eq!(t.get(i), Some(rows[i]), "get({i})");
            assert_eq!(t.iter_from(i).take(5).collect::<Vec<_>>(), rows[i..(i + 5).min(rows.len())], "iter_from({i})");
        }
        let leaked: &'static [u8] = Box::leak(t.bytes().to_vec().into_boxed_slice());
        assert!(Table::<Origins>::mapped(leaked).unwrap() == t);
        // Truncated compressed image must be rejected.
        assert!(Table::<Origins>::mapped(&leaked[..leaked.len() - 1]).is_none());
        // Search, FloorCursor leaping across chunks & within chunks, and backtracking.
        let mut seg = OSeg::on(&t);
        for extra in 0..10u32 {
            let l = lo + extra * 10;
            seg.push(TokenOrigin { lo: l, hi: l + 3, source: SourceSpan { file: 1, lo: 50 + extra, hi: 53 + extra } });
        }
        let mut all = rows.clone();
        all.extend_from_slice(seg.own());
        let v = seg.view();
        let mut cur = v.floor_cursor();
        for key in (0..lo + 120).step_by(37).chain([0, 99, 100, 101, lo - 1, lo, lo + 50, u32::MAX]) {
            let want = all.partition_point(|x| x.lo <= key).checked_sub(1).map(|i| (i, all[i]));
            assert_eq!(v.floor(key), want, "floor({key})");
            assert_eq!(cur.floor(key), want, "cursor({key})");
        }
        // Remap over a compressed table.
        let remapped = t.remap_files(|f| f + 7);
        let want_remap: Vec<_> = rows.iter().map(|o| { let mut o = *o; if o.source.file != 0 { o.source.file += 7; } o }).collect();
        assert_eq!(remapped.iter().collect::<Vec<_>>(), want_remap);

        // Unsorted compressed table (e.g. Maps) still matches slice partition_point/binary_search.
        let mut maps = Vec::with_capacity(2600);
        for i in 0..2600u32 {
            let key = if i == 1500 { 5 } else { i * 3 };
            maps.push((key, 1000 + (i % 12) * 4, (i % 4) + 1));
        }
        let tm = Table::<Maps>::from_rows(&maps);
        assert!(tm.compressed());
        assert!(!tm.sorted());
        assert_eq!(tm.iter().collect::<Vec<_>>(), maps);
        assert_eq!(tm.iter_rev().collect::<Vec<_>>(), maps.iter().rev().copied().collect::<Vec<_>>());
    }

    /// ns per lookup, plain rows (the old `origin_at` partition_point) against the table:
    /// `cargo test --release -p relax-front origin_table::tests::bench -- --nocapture`
    #[test]
    fn bench_lookup() {
        let mut rng = Rng(99);
        // macro expansion shaped rows: runs of copied fragment tokens, then call-site spans
        let mut rows = Vec::new();
        let mut lo = 0u32;
        let mut slo = 0u32;
        while rows.len() < 4096 {
            let len = rng.next() % 9 + 1;
            if rng.next() % 5 == 0 { slo = rng.next() % 3_000_000; }
            slo += len + rng.next() % 2;
            rows.push(TokenOrigin { lo, hi: lo + len, source: SourceSpan { file: 0, lo: slo, hi: slo + len } });
            lo += len + rng.next() % 2;
        }
        let t = Table::<Origins>::from_rows(&rows);
        println!("rows {} plain {} B encoded {} B ({:.2} B/row)", rows.len(), rows.len() * 20, t.bytes().len(), t.bytes().len() as f64 / rows.len() as f64);
        let probes: Vec<u32> = (0..4096).map(|_| rng.next() % lo).collect();
        let r: OSegRef<Origins> = (&t).into();
        for _ in 0..2 {
            let t0 = std::time::Instant::now();
            let mut acc = 0u64;
            for &p in &probes {
                let i = rows.partition_point(|o| o.lo <= p);
                if let Some(i) = i.checked_sub(1) { acc += rows[i].source.lo as u64; }
            }
            let plain = t0.elapsed();
            let t0 = std::time::Instant::now();
            let mut acc2 = 0u64;
            for &p in &probes {
                if let Some((_, o)) = r.floor(p) { acc2 += o.source.lo as u64; }
            }
            let packed = t0.elapsed();
            assert_eq!(acc, acc2);
            println!("lookup: plain {:.0} ns, table {:.0} ns", plain.as_nanos() as f64 / probes.len() as f64, packed.as_nanos() as f64 / probes.len() as f64);
        }
        let t0 = std::time::Instant::now();
        let n = t.iter().count();
        println!("sequential decode: {:.1} ns/row ({n} rows)", t0.elapsed().as_nanos() as f64 / n as f64);
        let t0 = std::time::Instant::now();
        let t2 = Table::<Origins>::from_rows(&rows);
        println!("encode: {:.1} ns/row ({} B)", t0.elapsed().as_nanos() as f64 / rows.len() as f64, t2.bytes().len());
    }
}
