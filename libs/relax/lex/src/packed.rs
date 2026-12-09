//! A file's published token array in 4 bytes per token (the 9 byte `Tok`, packed).
//!
//! Layout, `u32` words (the whole array is one aligned word slice, the same bytes whether
//! built in this process or mapped from a cache file):
//!   [n tokens, n escapes, bases (one per block of 64 tokens), rows (one per token), escapes]
//! A row is `kind | len << 8 | off << 16`: `lo = base[block] + off`, `hi = lo + len`.
//! A token that does not fit (length over 255, or more than 65535 bytes past the block's
//! lowest start) has the escape bit (0x80) in its row and the index of its `(lo, hi)` pair
//! in the escape table in the row's upper 24 bits. `get(i)` is O(1): one base, one row, at
//! most one escape pair; there is no cursor and no search.

use crate::lexer::{Span32, Tok, TokenSink, T};
use std::sync::{Arc, Mutex, Weak};

const BLOCK: usize = 64;
const ESCAPE: u32 = 0x80;
const L1_MAX_ENTRIES: usize = 8;
const L2_MAX_ENTRIES: usize = 128;
const L2_MAX_BYTES: usize = 16 * 1024 * 1024;

// the kind shares its byte with the escape bit
const _: () = assert!((T::LazyBody as u8) < 0x80);

/// Reconstructs the full uncompressed token array for a `PackedToks::sparse` image when a
/// caller reads an unretained token index (e.g. `def_src_size`, live reload, dep scan, verify).
pub trait TokProvider: Send + Sync {
    fn materialize(&self) -> PackedToks;
    /// Deterministic 4-byte-aligned representation for identity hashing (e.g. `reload::holding`).
    fn raw_words(&self) -> &[u32];
    /// Optional O(log attrs) attribute head token text (e.g. `"inline"`, `"track_caller"`,
    /// `"recursion_limit"`) directly from the mapped compact section without materializing source.
    fn attr_head_text(&self, _tok_idx: u32) -> Option<&'static str> {
        None
    }
}

struct SparseIndex {
    run_starts: &'static [u32],
    /// `[run_len, retained_offset]` per run (`len == 2 * run_starts.len()`).
    run_meta: &'static [u32],
    retained: PackedToks,
    provider: Arc<dyn TokProvider>,
}

struct L2Cache {
    /// MRU at index 0: `(provider weak, full PackedToks, heap_bytes)`.
    entries: Vec<(Weak<dyn TokProvider>, Arc<PackedToks>, usize)>,
    total_bytes: usize,
}

impl L2Cache {
    const fn new() -> Self {
        Self { entries: Vec::new(), total_bytes: 0 }
    }

    fn prune_dead(&mut self) {
        let mut i = 0;
        while i < self.entries.len() {
            if self.entries[i].0.strong_count() == 0 {
                let (_, _, bytes) = self.entries.remove(i);
                self.total_bytes = self.total_bytes.saturating_sub(bytes);
            } else {
                i += 1;
            }
        }
    }

    fn get(&mut self, key: *const dyn TokProvider) -> Option<Arc<PackedToks>> {
        let pos = self
            .entries
            .iter()
            .position(|(w, _, _)| std::ptr::eq(w.as_ptr(), key) && w.strong_count() > 0)?;
        if pos != 0 {
            let item = self.entries.remove(pos);
            self.entries.insert(0, item);
        }
        Some(self.entries[0].1.clone())
    }

    fn insert(&mut self, weak: Weak<dyn TokProvider>, built: Arc<PackedToks>) {
        self.prune_dead();
        let key = weak.as_ptr();
        if let Some(pos) = self.entries.iter().position(|(w, _, _)| std::ptr::eq(w.as_ptr(), key)) {
            let (_, _, bytes) = self.entries.remove(pos);
            self.total_bytes = self.total_bytes.saturating_sub(bytes);
        }
        let bytes = built.heap_bytes();
        if bytes <= L2_MAX_BYTES {
            self.entries.insert(0, (weak, built, bytes));
            self.total_bytes += bytes;
            while self.entries.len() > L2_MAX_ENTRIES || (self.total_bytes > L2_MAX_BYTES && self.entries.len() > 1) {
                if let Some((_, _, old)) = self.entries.pop() {
                    self.total_bytes = self.total_bytes.saturating_sub(old);
                }
            }
        }
    }
}

/// Shared bounded L2 LRU cache (<= 16 MiB / 128 files) so hot files (e.g. `core` files read by
/// `def_src_size` across worker threads) reconstruct at most once across the whole process.
static SPARSE_L2: Mutex<L2Cache> = Mutex::new(L2Cache::new());

thread_local! {
    /// Lock-free 8-slot per-thread L1 LRU fronting `SPARSE_L2`. Keyed by live `Weak` pointer
    /// identity checked with `strong_count() > 0` (ABA-safe, zero atomic writes on hit).
    static SPARSE_L1: std::cell::RefCell<Vec<(Weak<dyn TokProvider>, Arc<PackedToks>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Drops cached sparse reconstructions (called on in-place run restart).
pub fn clear_sparse_cache() {
    if let Ok(mut g) = SPARSE_L2.lock() {
        g.entries.clear();
        g.total_bytes = 0;
    }
    SPARSE_L1.with(|c| c.borrow_mut().clear());
}

impl SparseIndex {
    #[inline]
    fn retained_offset(&self, i: usize) -> Option<usize> {
        let idx = i as u32;
        let k = self.run_starts.partition_point(|&s| s <= idx);
        let run = k.checked_sub(1)?;
        let start = self.run_starts[run];
        let len = self.run_meta[run * 2];
        let delta = idx - start;
        if delta < len {
            Some(self.run_meta[run * 2 + 1] as usize + delta as usize)
        } else {
            None
        }
    }

    #[inline]
    fn with_materialized<R>(&self, f: impl Fn(&PackedToks) -> R) -> R {
        let key = Arc::as_ptr(&self.provider);
        let fast = SPARSE_L1.with(|c| {
            let mut v = c.borrow_mut();
            if let Some(pos) = v.iter().position(|(w, _)| std::ptr::eq(w.as_ptr(), key) && w.strong_count() > 0) {
                if pos != 0 {
                    let item = v.remove(pos);
                    v.insert(0, item);
                }
                return Some(f(&v[0].1));
            }
            None
        });
        if let Some(r) = fast {
            return r;
        }
        let full = self.materialize_cached();
        f(&full)
    }

    #[inline(never)]
    fn materialize_cached(&self) -> Arc<PackedToks> {
        let key = Arc::as_ptr(&self.provider);
        let l1_hit = SPARSE_L1.with(|c| {
            let mut v = c.borrow_mut();
            if let Some(pos) = v.iter().position(|(w, _)| std::ptr::eq(w.as_ptr(), key) && w.strong_count() > 0) {
                if pos != 0 {
                    let item = v.remove(pos);
                    v.insert(0, item);
                }
                return Some(v[0].1.clone());
            }
            None
        });
        if let Some(full) = l1_hit {
            return full;
        }
        let l2_hit = SPARSE_L2.lock().ok().and_then(|mut g| g.get(key));
        let built = match l2_hit {
            Some(full) => full,
            None => {
                // Materialize outside any lock or RefCell borrow so nested accesses cannot deadlock.
                let built = Arc::new(self.provider.materialize());
                if let Ok(mut g) = SPARSE_L2.lock() {
                    g.insert(Arc::downgrade(&self.provider), built.clone());
                }
                built
            }
        };
        let weak = Arc::downgrade(&self.provider);
        SPARSE_L1.with(|c| {
            let mut v = c.borrow_mut();
            v.retain(|(w, _)| !std::ptr::eq(w.as_ptr(), key) && w.strong_count() > 0);
            v.insert(0, (weak, built.clone()));
            if v.len() > L1_MAX_ENTRIES {
                v.truncate(L1_MAX_ENTRIES);
            }
        });
        built
    }
}

pub struct PackedToks {
    store: Store,
    n: usize,
    bases: *const u32,
    /// Null when `store` is `Store::Sparse`, keeping the hot `Owned`/`Mapped` fast path to one check.
    rows: *const u32,
    esc: *const u32,
}

enum Store {
    Owned(#[allow(dead_code)] Vec<u32>),
    Mapped(&'static [u32]),
    Sparse(Box<SparseIndex>),
}

/// Iterator over a `PackedToks` (borrows a direct slice, or holds one cached `Arc<PackedToks>`
/// for the entire scan of a `Sparse` token table without per-token TLS lookups).
pub struct PackedToksIter<'a> {
    backing: IterBacking<'a>,
    pos: usize,
    end: usize,
}

enum IterBacking<'a> {
    Direct(&'a PackedToks),
    Full(Arc<PackedToks>),
}

impl Iterator for PackedToksIter<'_> {
    type Item = Tok;
    #[inline]
    fn next(&mut self) -> Option<Tok> {
        if self.pos >= self.end {
            return None;
        }
        let i = self.pos;
        self.pos += 1;
        Some(match &self.backing {
            IterBacking::Direct(p) => p.at_direct(i),
            IterBacking::Full(p) => p.at_direct(i),
        })
    }
    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.end.saturating_sub(self.pos);
        (left, Some(left))
    }
}

impl ExactSizeIterator for PackedToksIter<'_> {}

// the pointers point into `store` (a heap Vec that is never changed, or a mapping that lives
// as long as the process)
unsafe impl Send for PackedToks {}
unsafe impl Sync for PackedToks {}

impl Default for PackedToks {
    fn default() -> Self { Self::encode(&[]) }
}

/// Packs a token stream one block at a time. Only the current block needs full spans.
pub struct PackedToksBuilder {
    n: usize,
    buf_kinds: [T; BLOCK],
    buf_spans: [Span32; BLOCK],
    buf_len: usize,
    bases: Vec<u32>,
    rows: Vec<u32>,
    esc: Vec<u32>,
}

impl PackedToksBuilder {
    pub fn with_capacity(est_tokens: usize) -> Self {
        let blocks = est_tokens.div_ceil(BLOCK);
        // Leave space for the header so an exact estimate writes rows at their final offsets.
        let mut rows = Vec::with_capacity(2 + blocks + est_tokens);
        rows.resize(2 + blocks, 0);
        Self {
            n: 0,
            buf_kinds: [T::Eof; BLOCK],
            buf_spans: [Span32::default(); BLOCK],
            buf_len: 0,
            bases: Vec::with_capacity(blocks),
            rows,
            esc: Vec::new(),
        }
    }

    #[inline(always)]
    pub fn push(&mut self, kind: T, lo: u32, hi: u32) {
        self.buf_kinds[self.buf_len] = kind;
        self.buf_spans[self.buf_len] = Span32 { lo, hi };
        self.buf_len += 1;
        if self.buf_len == BLOCK { self.flush_block(); }
    }

    #[inline(never)]
    fn flush_block(&mut self) {
        let spans = &self.buf_spans[..self.buf_len];
        let Some(base) = spans.iter().map(|s| s.lo).min() else { return };
        self.bases.push(base);
        self.rows.reserve(spans.len());
        for (&kind, &span) in self.buf_kinds.iter().zip(spans) {
            self.rows.push(pack_row(kind, span.lo, span.hi, base, &mut self.esc));
        }
        self.n += self.buf_len;
        self.buf_len = 0;
    }

    pub fn finish(mut self) -> PackedToks {
        self.flush_block();
        let n = self.n;
        let blocks = self.bases.len();
        let mut words = self.rows;
        let old_header = words.len() - n;
        let header = 2 + blocks;
        let total = header + n + self.esc.len();
        words.reserve_exact(total.saturating_sub(words.len()));
        if header != old_header {
            if header > old_header { words.resize(header + n, 0); }
            words.copy_within(old_header..old_header + n, header);
            words.truncate(header + n);
        }
        words[0] = n as u32;
        words[1] = (self.esc.len() / 2) as u32;
        words[2..header].copy_from_slice(&self.bases);
        words.extend_from_slice(&self.esc);
        let (bases, rows, esc) = PackedToks::pointers(&words, n, blocks);
        PackedToks { n, bases, rows, esc, store: Store::Owned(words) }
    }
}

impl TokenSink for PackedToksBuilder {
    #[inline(always)]
    fn push(&mut self, kind: T, lo: u32, hi: u32) { PackedToksBuilder::push(self, kind, lo, hi); }
}

#[inline]
fn pack_row(kind: T, lo: u32, hi: u32, base: u32, esc: &mut Vec<u32>) -> u32 {
    let kind = kind as u32;
    if hi >= lo && hi - lo <= 255 && lo - base <= 0xffff {
        kind | (hi - lo) << 8 | (lo - base) << 16
    } else {
        let e = (esc.len() / 2) as u32;
        assert!(e < 1 << 24, "more than 16M escaped tokens in one file");
        esc.extend_from_slice(&[lo, hi]);
        kind | ESCAPE | e << 8
    }
}

impl PackedToks {
    /// The array for `toks`.
    pub fn encode(toks: &[Tok]) -> Self {
        let n = toks.len();
        let nb = n.div_ceil(BLOCK);
        let mut words: Vec<u32> = Vec::with_capacity(2 + nb + n);
        words.extend_from_slice(&[n as u32, 0]);
        let mut esc: Vec<u32> = Vec::new();
        for block in toks.chunks(BLOCK) {
            words.push(block.iter().map(|t| t.lo).min().unwrap_or(0));
        }
        for (i, t) in toks.iter().enumerate() {
            let base = words[2 + i / BLOCK];
            let row = pack_row(t.kind, t.lo, t.hi, base, &mut esc);
            words.push(row);
        }
        words[1] = (esc.len() / 2) as u32;
        words.extend_from_slice(&esc);
        words.shrink_to_fit();
        let (bases, rows, escp) = Self::pointers(&words, n, nb);
        Self { n, bases, rows, esc: escp, store: Store::Owned(words) }
    }

    pub fn encode_soa(kinds: &[T], spans: &[Span32]) -> Self {
        assert_eq!(kinds.len(), spans.len());
        let mut builder = PackedToksBuilder::with_capacity(kinds.len());
        for (&kind, &span) in kinds.iter().zip(spans) {
            builder.push(kind, span.lo, span.hi);
        }
        builder.finish()
    }

    /// An array stored by `words()`; None when the words are not a whole, valid array.
    pub fn mapped(words: &'static [u32]) -> Option<Self> {
        let (n, ne) = (*words.first()? as usize, *words.get(1)? as usize);
        let nb = n.div_ceil(BLOCK);
        let rows_start = 2usize.checked_add(nb)?;
        let esc_start = rows_start.checked_add(n)?;
        let total = esc_start.checked_add(ne.checked_mul(2)?)?;
        if words.len() != total { return None; }
        let max_kind = T::LazyBody as u32;
        for &row in &words[rows_start..esc_start] {
            if (row & 0x7f) > max_kind { return None; }
            if row & ESCAPE != 0 && (row >> 8) as usize >= ne { return None; }
        }
        let (bases, rows, esc) = Self::pointers(words, n, nb);
        Some(Self { n, bases, rows, esc, store: Store::Mapped(words) })
    }

    /// A compact mapped token table: retained AST-indexed runs live uncompressed in `retained`
    /// for O(log runs) zero-alloc reads; any unretained index reconstructs through `provider`
    /// into a bounded 2-slot thread-local LRU cache.
    pub fn sparse(
        total_len: usize,
        run_starts: &'static [u32],
        run_meta: &'static [u32],
        retained: PackedToks,
        provider: Arc<dyn TokProvider>,
    ) -> Option<Self> {
        if run_meta.len() != run_starts.len().checked_mul(2)? || !retained.is_mapped() {
            return None;
        }
        let mut prev_end = 0usize;
        for (idx, &start) in run_starts.iter().enumerate() {
            let start = start as usize;
            let len = run_meta[idx * 2] as usize;
            let off = run_meta[idx * 2 + 1] as usize;
            if len == 0 || start < prev_end {
                return None;
            }
            let end = start.checked_add(len)?;
            if end > total_len || off.checked_add(len)? > retained.len() {
                return None;
            }
            prev_end = end;
        }
        Some(Self {
            n: total_len,
            bases: std::ptr::null(),
            rows: std::ptr::null(),
            esc: std::ptr::null(),
            store: Store::Sparse(Box::new(SparseIndex { run_starts, run_meta, retained, provider })),
        })
    }

    fn pointers(words: &[u32], n: usize, nb: usize) -> (*const u32, *const u32, *const u32) {
        let p = words.as_ptr();
        unsafe { (p.add(2), p.add(2 + nb), p.add(2 + nb + n)) }
    }

    /// The array's words (what a plain cache image stores; for `Sparse`, the compact image's
    /// deterministic aligned words).
    pub fn words(&self) -> &[u32] {
        match &self.store {
            Store::Owned(v) => v,
            Store::Mapped(s) => s,
            Store::Sparse(s) => s.provider.raw_words(),
        }
    }
    pub fn is_mapped(&self) -> bool { matches!(self.store, Store::Mapped(_) | Store::Sparse(_)) }
    pub fn is_sparse(&self) -> bool { matches!(self.store, Store::Sparse(_)) }
    /// Attribute head token text directly from a compact sparse image without materializing source.
    #[inline]
    pub fn attr_head_text(&self, i: usize) -> Option<&'static str> {
        match &self.store {
            Store::Sparse(s) => s.provider.attr_head_text(i as u32),
            _ => None,
        }
    }
    /// Heap bytes this array holds (0 when mapped or sparse).
    pub fn heap_bytes(&self) -> usize {
        match &self.store {
            Store::Owned(v) => v.capacity() * 4,
            Store::Mapped(_) | Store::Sparse(_) => 0,
        }
    }
    /// The same array over a mapping: the owned words are dropped.
    pub fn len(&self) -> usize { self.n }
    pub fn is_empty(&self) -> bool { self.n == 0 }

    #[inline(always)]
    fn at_direct(&self, i: usize) -> Tok {
        unsafe {
            let row = *self.rows.add(i);
            let kind: T = std::mem::transmute::<u8, T>((row & 0x7f) as u8);
            if row & ESCAPE == 0 {
                let lo = *self.bases.add(i / BLOCK) + (row >> 16);
                Tok { kind, lo, hi: lo + (row >> 8 & 0xff) }
            } else {
                let e = self.esc.add(2 * (row >> 8) as usize);
                Tok { kind, lo: *e, hi: *e.add(1) }
            }
        }
    }

    #[inline(never)]
    fn at_sparse(&self, i: usize) -> Tok {
        let Store::Sparse(s) = &self.store else { unreachable!() };
        if let Some(off) = s.retained_offset(i) {
            return s.retained.at_direct(off);
        }
        s.with_materialized(|full| full.at_direct(i))
    }

    #[inline(never)]
    fn kind_at_sparse(&self, i: usize) -> T {
        let Store::Sparse(s) = &self.store else { unreachable!() };
        if let Some(off) = s.retained_offset(i) {
            return s.retained.kind_at(off);
        }
        s.with_materialized(|full| full.kind_at(i))
    }

    /// Token `i` (the caller keeps `i < len()`).
    #[inline]
    pub fn at(&self, i: usize) -> Tok {
        assert!(i < self.n, "token {i} of {}", self.n);
        if !self.rows.is_null() {
            self.at_direct(i)
        } else {
            self.at_sparse(i)
        }
    }
    /// Only the kind of token `i` (the caller keeps `i < len()`): the parser's peeks read nothing else.
    #[inline]
    pub fn kind_at(&self, i: usize) -> T {
        assert!(i < self.n, "token {i} of {}", self.n);
        if !self.rows.is_null() {
            unsafe { std::mem::transmute::<u8, T>((*self.rows.add(i) & 0x7f) as u8) }
        } else {
            self.kind_at_sparse(i)
        }
    }
    #[inline]
    pub fn get(&self, i: usize) -> Option<Tok> { (i < self.n).then(|| self.at(i)) }
    pub fn last(&self) -> Option<Tok> { self.n.checked_sub(1).map(|i| self.at(i)) }
    pub fn iter(&self) -> PackedToksIter<'_> { self.iter_from(0) }
    /// Tokens from `start` on.
    pub fn iter_from(&self, start: usize) -> PackedToksIter<'_> {
        let pos = start.min(self.n);
        let backing = match &self.store {
            Store::Owned(_) | Store::Mapped(_) => IterBacking::Direct(self),
            Store::Sparse(s) => {
                if pos >= self.n {
                    IterBacking::Direct(self)
                } else {
                    IterBacking::Full(s.materialize_cached())
                }
            }
        };
        PackedToksIter { backing, pos, end: self.n }
    }
    /// Tokens [lo, hi) (the caller keeps lo <= hi <= len()).
    pub fn range(&self, lo: usize, hi: usize) -> Vec<Tok> {
        if !self.rows.is_null() {
            (lo..hi).map(|i| self.at_direct(i)).collect()
        } else {
            let Store::Sparse(s) = &self.store else { unreachable!() };
            // Fast path when the entire requested slice falls inside one retained run.
            if lo == hi {
                return Vec::new();
            }
            if let Some(off) = s.retained_offset(lo) {
                let k = s.run_starts.partition_point(|&st| st <= lo as u32) - 1;
                let end = s.run_starts[k] as usize + s.run_meta[k * 2] as usize;
                if hi <= end {
                    return (off..off + (hi - lo)).map(|j| s.retained.at_direct(j)).collect();
                }
            }
            let full = s.materialize_cached();
            (lo..hi).map(|i| full.at_direct(i)).collect()
        }
    }
    pub fn to_vec(&self) -> Vec<Tok> { self.range(0, self.n) }
    /// slice::partition_point over the tokens
    pub fn partition_point(&self, mut pred: impl FnMut(&Tok) -> bool) -> usize {
        if !self.rows.is_null() {
            let (mut lo, mut hi) = (0, self.n);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if pred(&self.at_direct(mid)) { lo = mid + 1 } else { hi = mid }
            }
            lo
        } else {
            let Store::Sparse(s) = &self.store else { unreachable!() };
            let full = s.materialize_cached();
            let (mut lo, mut hi) = (0, self.n);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if pred(&full.at_direct(mid)) { lo = mid + 1 } else { hi = mid }
            }
            lo
        }
    }
    /// Token-by-token semantic equality across Owned, Mapped, and Sparse representations.
    pub fn same_tokens(&self, other: &Self) -> bool {
        if self.n != other.n {
            return false;
        }
        if !self.rows.is_null() && !other.rows.is_null() {
            return self.words() == other.words();
        }
        self.iter().zip(other.iter()).all(|(a, b)| a == b)
    }
}

impl From<&[Tok]> for PackedToks {
    fn from(toks: &[Tok]) -> Self { Self::encode(toks) }
}
impl From<Vec<Tok>> for PackedToks {
    fn from(toks: Vec<Tok>) -> Self { Self::encode(&toks) }
}

impl std::fmt::Debug for PackedToks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.debug_list().entries(self.iter()).finish() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_toks_direct_emit_matches_legacy() {
        use crate::lexer::{lex, lex_into, LexToks};

        let mut shapes = vec![Tok { kind: T::Ident, lo: 100, hi: 101 }; 65];
        shapes[1] = Tok { kind: T::Str, lo: 0xffff, hi: 0xffff + 255 };
        shapes[2] = Tok { kind: T::Str, lo: 0x10000, hi: 0x10000 };
        shapes[3] = Tok { kind: T::RawBody, lo: 0, hi: 256 };
        shapes[4] = Tok { kind: T::Interp, lo: u32::MAX, hi: 0 };
        shapes[64] = Tok { kind: T::Eof, lo: u32::MAX, hi: u32::MAX };
        for len in [0, 1, 63, 64, 65] {
            let toks = &shapes[..len];
            let expected = PackedToks::encode(toks);
            for estimate in [0, len, 193] {
                let mut builder = PackedToksBuilder::with_capacity(estimate);
                for t in toks { builder.push(t.kind, t.lo, t.hi); }
                assert_eq!(builder.finish().words(), expected.words(), "len {len}, estimate {estimate}");
            }
            let soa = LexToks::from_aos(toks);
            assert_eq!(PackedToks::encode_soa(&soa.kinds, &soa.spans).words(), expected.words());
        }
        crate::for_each_relax_source(|path, src| {
            let mut aos = Vec::new();
            let result = lex(src, 2021, &mut aos);
            let mut builder = PackedToksBuilder::with_capacity(aos.len());
            assert_eq!(lex_into(src, 2021, &mut builder), result, "lex {path:?}");
            let expected = PackedToks::encode(&aos);
            assert_eq!(builder.finish().words(), expected.words(), "stream {path:?}");
            let soa = LexToks::from_aos(&aos);
            assert_eq!(PackedToks::encode_soa(&soa.kinds, &soa.spans).words(), expected.words(), "SoA {path:?}");
        });
    }

    /// A skeleton lex's `T::LazyBody` tokens (W2.3a): an empty body (`lo == hi`), a body over 255
    /// bytes (escaped) and one past a 64 KiB offset, through the stream builder, `encode` and a
    /// mapped image.
    #[test]
    fn packed_toks_round_trip_skeleton_lazy_bodies() {
        let src = format!("fn e() {{}}\nfn long() {{ {} }}\n{}\nfn far() {{ x }}", "a + ".repeat(100), " ".repeat(70000));
        let sk = crate::lexer::lex_skeleton_soa(src.as_bytes(), 2021).unwrap();
        let lazy: Vec<Tok> = (0..sk.len()).map(|i| sk.at(i)).filter(|t| t.kind == T::LazyBody).collect();
        assert_eq!(lazy.len(), 3);
        let spans: Vec<(u32, u32)> = lazy.iter().map(|t| (t.lo, t.hi)).collect();
        assert_eq!(spans[0].0, spans[0].1, "empty body");
        assert!(spans[1].1 - spans[1].0 > 255 && spans[2].0 > 70000, "{spans:?}");
        let mut builder = PackedToksBuilder::with_capacity(sk.len());
        crate::lexer::lex_skeleton_into(src.as_bytes(), 2021, &mut builder, None).unwrap();
        let streamed = builder.finish();
        assert_eq!(streamed.words(), PackedToks::encode_soa(&sk.kinds, &sk.spans).words());
        assert_eq!(streamed.words(), PackedToks::encode(&sk.to_aos()).words());
        let mapped = PackedToks::mapped(Box::leak(streamed.words().to_vec().into_boxed_slice())).unwrap();
        assert_eq!(mapped.to_vec(), sk.to_aos());
    }

    #[test]
    fn round_trips_every_shape() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |m: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; (seed % m) as u32 };
        for n in [0usize, 1, 63, 64, 65, 200, 1000] {
            let mut toks = Vec::new();
            let mut pos = 0u32;
            for _ in 0..n {
                let kind = unsafe { std::mem::transmute::<u8, T>(next(T::LazyBody as u64 + 1) as u8) };
                pos += next(4);
                let len = match next(20) { 0 => 256 + next(70000), 1 => 255, 2 => 0, _ => next(12) };
                let lo = match next(30) { 0 => next(1 << 31), 1 => pos.saturating_sub(next(100000)), 2 => pos + 70000, _ => pos };
                // hi < lo only for a degenerate token
                toks.push(Tok { kind, lo, hi: if next(50) == 0 { lo.wrapping_sub(1) } else { lo + len } });
                pos = pos.max(lo);
            }
            let p = PackedToks::encode(&toks);
            assert_eq!(p.len(), n);
            assert_eq!(p.to_vec(), toks);
            let words: &'static [u32] = Box::leak(p.words().to_vec().into_boxed_slice());
            let m = PackedToks::mapped(words).unwrap();
            for (i, t) in toks.iter().enumerate() { assert_eq!(m.at(i), *t); }
            assert!(m.get(n).is_none());
            for key in [0, 100, 5000, 1 << 20] {
                let sorted: Vec<Tok> = { let mut v = toks.clone(); v.sort_by_key(|t| t.lo); v };
                let ps = PackedToks::encode(&sorted);
                assert_eq!(ps.partition_point(|t| t.lo <= key), sorted.partition_point(|t| t.lo <= key));
            }
        }
        assert!(PackedToks::mapped(Box::leak(vec![5u32, 0].into_boxed_slice())).is_none());
    }

    #[test]
    fn sparse_retained_hits_without_provider_and_falls_back_on_miss() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct MockProvider {
            toks: Vec<Tok>,
            calls: AtomicUsize,
            raw: &'static [u32],
        }
        impl TokProvider for MockProvider {
            fn materialize(&self) -> PackedToks {
                self.calls.fetch_add(1, Ordering::SeqCst);
                PackedToks::encode(&self.toks)
            }
            fn raw_words(&self) -> &[u32] {
                self.raw
            }
        }

        let toks: Vec<Tok> = (0..120u32)
            .map(|i| Tok {
                kind: if i % 2 == 0 { T::Ident } else { T::Comma },
                lo: i * 5,
                hi: i * 5 + 3,
            })
            .collect();
        // Retain runs [0..3), [20..25), [119..120)
        let mut retained_toks = Vec::new();
        retained_toks.extend_from_slice(&toks[0..3]);
        retained_toks.extend_from_slice(&toks[20..25]);
        retained_toks.extend_from_slice(&toks[119..120]);
        let ret_packed = PackedToks::encode(&retained_toks);
        let ret_words: &'static [u32] = Box::leak(ret_packed.words().to_vec().into_boxed_slice());
        let ret_mapped = PackedToks::mapped(ret_words).unwrap();
        let starts: &'static [u32] = Box::leak(vec![0, 20, 119].into_boxed_slice());
        let meta: &'static [u32] = Box::leak(vec![3, 0, 5, 3, 1, 8].into_boxed_slice());
        let raw: &'static [u32] = Box::leak(vec![120, 3, 42].into_boxed_slice());
        let prov = Arc::new(MockProvider { toks: toks.clone(), calls: AtomicUsize::new(0), raw });
        let sp = PackedToks::sparse(toks.len(), starts, meta, ret_mapped, prov.clone()).unwrap();
        assert!(sp.is_mapped() && sp.is_sparse() && sp.heap_bytes() == 0);
        assert_eq!(sp.words(), raw);

        // Retained indices must NOT invoke provider!
        for i in [0, 1, 2, 20, 22, 24, 119] {
            assert_eq!(sp.at(i), toks[i]);
            assert_eq!(sp.kind_at(i), toks[i].kind);
        }
        assert_eq!(sp.range(20, 25), toks[20..25]);
        assert_eq!(prov.calls.load(Ordering::SeqCst), 0);

        // Unretained index materializes ONCE and hits the L1/L2 LRU thereafter, including from another thread.
        assert_eq!(sp.at(10), toks[10]);
        assert_eq!(sp.at(55), toks[55]);
        assert_eq!(sp.kind_at(88), toks[88].kind);
        assert_eq!(sp.partition_point(|t| t.lo < 300), toks.partition_point(|t| t.lo < 300));
        assert_eq!(sp.to_vec(), toks);
        assert!(sp.same_tokens(&PackedToks::encode(&toks)));
        assert_eq!(prov.calls.load(Ordering::SeqCst), 1);

        let sp_arc = Arc::new(sp);
        let sp_other = sp_arc.clone();
        let expected_55 = toks[55];
        std::thread::spawn(move || {
            assert_eq!(sp_other.at(55), expected_55);
        })
        .join()
        .unwrap();
        assert_eq!(prov.calls.load(Ordering::SeqCst), 1, "shared L2 LRU must avoid re-materializing on another thread");

        clear_sparse_cache();
        assert_eq!(sp_arc.at(55), expected_55);
        assert_eq!(prov.calls.load(Ordering::SeqCst), 2, "clear_sparse_cache must drop cached reconstructions");

        // Malformed runs are rejected.
        let ret2 = PackedToks::mapped(ret_words).unwrap();
        let bad_starts: &'static [u32] = Box::leak(vec![20, 10].into_boxed_slice());
        let bad_meta: &'static [u32] = Box::leak(vec![2, 0, 2, 2].into_boxed_slice());
        assert!(PackedToks::sparse(120, bad_starts, bad_meta, ret2, prov).is_none());
    }

    #[test]
    fn mapped_rejects_corrupt_kind_and_oob_escape() {
        let valid = PackedToks::encode(&[Tok { kind: T::Ident, lo: 0, hi: 300 }]);
        assert_eq!(valid.words()[0], 1);
        assert_eq!(valid.words()[1], 1);
        // Corrupt kind tag past T::LazyBody must be rejected before transmute.
        let mut bad_kind = valid.words().to_vec();
        bad_kind[3] = (bad_kind[3] & !0x7f) | ((T::LazyBody as u32) + 1);
        assert!(PackedToks::mapped(Box::leak(bad_kind.into_boxed_slice())).is_none());
        // Out-of-bounds escape index (>= ne) must be rejected before raw pointer read.
        let mut bad_esc = valid.words().to_vec();
        bad_esc[3] = (T::Ident as u32) | ESCAPE | (1u32 << 8);
        assert!(PackedToks::mapped(Box::leak(bad_esc.into_boxed_slice())).is_none());
        // Overflowing escape table count must be rejected safely.
        assert!(PackedToks::mapped(Box::leak(vec![0u32, u32::MAX].into_boxed_slice())).is_none());
    }
}
