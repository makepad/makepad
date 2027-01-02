// ported from N:rustc_expand/src/config.rs @8d1a764 (crate feature selection)
// Relax's program table; the item-lowering parts follow N:rustc_ast_lowering/src/item.rs @8d1a764 (cited per function)
//! The whole program: crates, parsed files, interned names, definitions and
//! module scopes. Item collection, `use` resolution (fixpoint) and path lookup.

use crate::ast::*;
use crate::cfg::{CfgSet, Src};
use crate::def_collector::NodeId;
use crate::parser::ParsedFile;
use crate::fxhash::HashMap;
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

mod collected;
mod metadata;
mod privacy;
pub use privacy::PrivacyError;
mod rsim;
pub use rsim::{MacBinding, MacRes, SimDiag, SimKind};
mod attrs;
mod validate;

pub type Sym = u32;

/// Macros Relax implements itself (dialect rule R2); importing them is a no-op.
pub const BUILTIN_MACROS: &[&str] = &[
    "format", "format_args", "print", "println", "eprint", "eprintln", "write", "writeln", "panic", "vec",
    "assert", "assert_eq", "assert_ne", "debug_assert", "debug_assert_eq", "debug_assert_ne", "matches",
    "unreachable", "todo", "unimplemented", "cfg", "concat", "stringify", "line", "file", "column",
    "module_path", "include_str", "include_bytes", "env", "option_env", "thread_local", "asm", "smallvec",
    // core::prelude::v1's other built-in macros (`use core::{compile_error, prelude::v1::derive}`)
    "compile_error", "include", "global_asm", "naked_asm", "derive", "test", "bench", "global_allocator",
    "test_case", "trace_macros", "log_syntax", "concat_idents", "cfg_accessible", "cfg_eval", "derive_const",
    "alloc_error_handler", "assert_matches", "const_format_args",
];

/// Clones share one symbol space. While a reader holds a clone, the load-time
/// prefix stays fixed and both sides publish new names through the late table.
#[derive(Clone, Default)]
pub struct Interner {
    /// load-time names restored from a collected image, read in place (ids 0..image.len())
    image: Option<MappedSyms<'static>>,
    flat: std::sync::Arc<FlatSyms>,
    late: std::sync::Arc<LateSyms>,
}

/// Above this symbol count, `MappedSyms` falls back from 1-word (24-bit id + 8-bit hash tag)
/// slots to 2-word (32-bit id + 32-bit hash tag) power-of-two slots.
const COMPACT_SYM_LIMIT: usize = (1 << 24) - 1;

/// An interner's names in a collected image: offsets into one string section, and an
/// open-addressed lookup table (FxHash of the bytes, linear probing) storing id + 1 with an
/// inline hash tag so a probe compares strings only on a likely match.
#[derive(Clone)]
struct MappedSyms<'a> {
    offsets: &'a [u32],
    bytes: &'a [u8],
    table: &'a [u32],
}
impl<'a> MappedSyms<'a> {
    fn len(&self) -> usize { self.offsets.len().saturating_sub(1) }
    fn str(&self, i: usize) -> &'a str {
        let b = &self.bytes[self.offsets[i] as usize..self.offsets[i + 1] as usize];
        // Each range was appended from a complete str. Mapped sections are certified by the store.
        unsafe { std::str::from_utf8_unchecked(b) }
    }
    fn get_with_hash(&self, s: &[u8], h: u64) -> Option<Sym> {
        if self.table.is_empty() { return None; }
        if self.len() < COMPACT_SYM_LIMIT {
            let size = self.table.len();
            let tag = (h as u32) << 24;
            let mut at = fast_range(h, size);
            loop {
                let e = self.table[at];
                if e == 0 { return None; }
                if (e & 0xff00_0000) == tag {
                    let id = (e & 0x00ff_ffff) - 1;
                    if same_bytes(self.str(id as usize).as_bytes(), s) { return Some(id); }
                }
                at += 1;
                if at == size { at = 0; }
            }
        }
        let size = self.table.len() / 2;
        let tag = h as u32;
        let mut at = (h >> (64 - size.trailing_zeros())) as usize;
        loop {
            let e = self.table[at * 2];
            if e == 0 { return None; }
            if self.table[at * 2 + 1] == tag && same_bytes(self.str(e as usize - 1).as_bytes(), s) { return Some(e - 1); }
            at = (at + 1) & (size - 1);
        }
    }
}
#[inline]
pub(crate) fn sym_hash(s: impl AsRef<[u8]>) -> u64 {
    use std::hash::Hasher;
    let mut h = crate::fxhash::FxHasher::default();
    h.write(s.as_ref());
    h.finish()
}
/// `a == b` in whole words. Most names are 8 bytes or shorter, where a call to memcmp costs
/// more than the comparison.
#[inline]
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    let n = a.len();
    if n != b.len() { return false; }
    let w8 = |s: &[u8], i: usize| u64::from_ne_bytes(s[i..i + 8].try_into().unwrap());
    let w4 = |s: &[u8], i: usize| u32::from_ne_bytes(s[i..i + 4].try_into().unwrap());
    // the last word may overlap the one before it
    if n >= 8 {
        let mut i = 0;
        while i + 8 < n {
            if w8(a, i) != w8(b, i) { return false; }
            i += 8;
        }
        return w8(a, n - 8) == w8(b, n - 8);
    }
    if n >= 4 { return w4(a, 0) == w4(b, 0) && w4(a, n - 4) == w4(b, n - 4); }
    a.iter().zip(b).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}
#[inline]
fn fast_range(h: u64, size: usize) -> usize {
    // FxHash's multiply-rotate mix leaves its best entropy in the high bits.
    ((h as u128 * size as u128) >> 64) as usize
}

/// First symbol of Interner::intern_late's names (disjoint from load-time interning).
pub const LATE_SYM: Sym = 0x4000_0000;

/// The same three sections as a collected image, grown during load.
#[derive(Default)]
pub(crate) struct FlatSyms {
    offsets: Vec<u32>,
    bytes: Vec<u8>,
    table: Vec<u32>,
}

impl FlatSyms {
    fn view(&self) -> MappedSyms<'_> {
        MappedSyms { offsets: &self.offsets, bytes: &self.bytes, table: &self.table }
    }
    fn len(&self) -> usize { self.offsets.len().saturating_sub(1) }
    fn str(&self, local: usize) -> &str { self.view().str(local) }
    pub(crate) fn get_with_hash(&self, s: &[u8], h: u64) -> Option<Sym> { self.view().get_with_hash(s, h) }

    fn insert_slot(table: &mut [u32], wide: bool, local: u32, h: u64) {
        let stride = if wide { 2 } else { 1 };
        let cap = table.len() / stride;
        // For a power-of-two wide table, fast_range selects the high log2(cap) bits.
        let mut at = fast_range(h, cap) * stride;
        while table[at] != 0 {
            at += stride;
            if at == table.len() { at = 0; }
        }
        if wide {
            table[at] = local + 1;
            table[at + 1] = h as u32;
        } else {
            table[at] = ((h as u32) << 24) | (local + 1);
        }
    }

    pub(crate) fn insert(&mut self, s: &str, h: u64) -> Sym {
        let n = self.len();
        let wide = n + 1 >= COMPACT_SYM_LIMIT;
        let stride = if n >= COMPACT_SYM_LIMIT { 2 } else { 1 };
        let cap = self.table.len() / stride;
        if cap == 0 || (n + 1) * 4 >= cap * 3 || n + 1 == COMPACT_SYM_LIMIT {
            let new_cap = (cap * 2).max(64);
            let mut table = vec![0; if wide { new_cap * 2 } else { new_cap }];
            for i in 0..n {
                Self::insert_slot(&mut table, wide, i as u32, sym_hash(self.str(i)));
            }
            self.table = table;
        }
        let end = u32::try_from(self.bytes.len() + s.len()).expect("symbol section size");
        if self.offsets.is_empty() { self.offsets.push(0); }
        self.bytes.extend_from_slice(s.as_bytes());
        self.offsets.push(end);
        Self::insert_slot(&mut self.table, wide, n as u32, h);
        n as u32
    }
}

#[derive(Clone, Copy)]
struct LateSpan {
    ptr: *const u8,
    len: u32,
    hash32: u32,
}

// The writer initializes a disjoint range before publication and never writes it again.
// Only LateSyms uses these pointers, and it owns the chunks for the full borrow.
unsafe impl Send for LateSpan {}
unsafe impl Sync for LateSpan {}

struct LateTable {
    slots: Box<[AtomicU64]>,
    mask: usize,
}

impl LateTable {
    fn insert(&self, idx: usize, hash32: u32, order: Ordering) {
        let mut at = hash32 as usize & self.mask;
        while self.slots[at].load(Ordering::Relaxed) != 0 {
            at = (at + 1) & self.mask;
        }
        self.slots[at].store((u64::from(hash32) << 32) | (idx as u64 + 1), order);
    }
}

#[derive(Default)]
struct LateWriter {
    // Earlier ranges can be borrowed as str while the sole writer fills the unused tail.
    byte_chunks: Vec<Box<[UnsafeCell<u8>]>>,
    cur_off: usize,
    retired_tables: Vec<*mut LateTable>,
    count: usize,
}

// Moving the writer transfers ownership of its retired tables. Access is serialized by its mutex.
unsafe impl Send for LateWriter {}

struct LateSyms {
    entries: crate::conc::AppendVec<LateSpan>,
    table: AtomicPtr<LateTable>,
    writer: relax_session::sync::Mutex<LateWriter>,
}

impl Default for LateSyms {
    fn default() -> Self {
        // AppendVec reserves its pointer directory as zero pages; spans are allocated on demand.
        let capacity = (u32::MAX - LATE_SYM) as usize + 1;
        Self { entries: crate::conc::AppendVec::new_kept(capacity), table: Default::default(), writer: Default::default() }
    }
}

impl LateSyms {
    fn get(&self, s: &str, h: u64) -> Option<Sym> {
        let table = self.table.load(Ordering::Acquire);
        // Old tables stay owned until exclusive drop, including across concurrent growth.
        let table = unsafe { table.as_ref() }?;
        let hash32 = (h >> 32) as u32;
        let mut at = hash32 as usize & table.mask;
        loop {
            let slot = table.slots[at].load(Ordering::Acquire);
            if slot == 0 { return None; }
            if (slot >> 32) as u32 == hash32 {
                let idx = slot as u32 - 1;
                let span = self.entries[idx as usize];
                if span.len as usize == s.len() && unsafe { std::slice::from_raw_parts(span.ptr, s.len()) } == s.as_bytes() {
                    return Some(LATE_SYM + idx);
                }
            }
            at = (at + 1) & table.mask;
        }
    }

    fn str(&self, local: usize) -> Option<&str> {
        if local >= self.entries.len() { return None; }
        let span = self.entries[local];
        // AppendVec's acquire read observes the complete UTF-8 bytes copied before push.
        Some(unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(span.ptr, span.len as usize)) })
    }

    fn intern(&self, s: &str, h: u64) -> Sym {
        let _k = crate::zone_alloc::kept();
        let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = self.get(s, h) { return id; }
        let id = LATE_SYM.checked_add(u32::try_from(w.count).expect("late symbol index")).expect("late symbol range");
        let len = u32::try_from(s.len()).expect("late symbol length");
        if w.byte_chunks.last().is_none_or(|chunk| chunk.len() - w.cur_off < s.len()) {
            let cap = 65_536.max(s.len());
            w.byte_chunks.push((0..cap).map(|_| UnsafeCell::new(0)).collect());
            w.cur_off = 0;
        }
        let chunk = w.byte_chunks.last().unwrap();
        // Only this writer accesses the unused tail. Do not take a mutable slice of the
        // whole chunk: other threads may still be reading already published strings.
        let ptr = unsafe { chunk.as_ptr().add(w.cur_off).cast::<u8>().cast_mut() };
        unsafe { std::ptr::copy_nonoverlapping(s.as_ptr(), ptr, s.len()) };
        w.cur_off += s.len();
        let hash32 = (h >> 32) as u32;
        let idx = self.entries.push(LateSpan { ptr, len, hash32 });
        let old = self.table.load(Ordering::Relaxed);
        let cap = unsafe { old.as_ref() }.map_or(0, |t| t.slots.len());
        if cap == 0 || (idx + 1) * 4 >= cap * 3 {
            let new_cap = (cap * 2).max(64);
            let table = Box::new(LateTable {
                slots: (0..new_cap).map(|_| AtomicU64::new(0)).collect(),
                mask: new_cap - 1,
            });
            for (i, span) in self.entries.iter().enumerate() {
                table.insert(i, span.hash32, Ordering::Relaxed);
            }
            let old = self.table.swap(Box::into_raw(table), Ordering::AcqRel);
            if !old.is_null() { w.retired_tables.push(old); }
        } else {
            // Release publishes the initialized span and its bytes to readers of this slot.
            unsafe { &*old }.insert(idx, hash32, Ordering::Release);
        }
        w.count += 1;
        id
    }
}

impl Drop for LateSyms {
    fn drop(&mut self) {
        let current = *self.table.get_mut();
        if !current.is_null() { unsafe { drop(Box::from_raw(current)) }; }
        let w = self.writer.get_mut().unwrap_or_else(|e| e.into_inner());
        for table in w.retired_tables.drain(..) {
            // Exclusive drop precludes readers. Each swapped-out box appears exactly once.
            unsafe { drop(Box::from_raw(table)) };
        }
    }
}

impl Interner {
    pub fn shares_symbols_with(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.late, &other.late)
    }

    /// Interns `s` through a shared reference.
    pub fn intern_late(&self, s: &str) -> Sym {
        let h = sym_hash(s);
        self.get_with_hash(s, h).unwrap_or_else(|| self.late.intern(s, h))
    }

    pub fn intern(&mut self, s: &str) -> Sym {
        let h = sym_hash(s);
        self.loaded(s.as_bytes(), h).unwrap_or_else(|| self.insert_unloaded(s, h))
    }

    /// A byte match with a loaded symbol already proves UTF-8 validity.
    fn intern_bytes(&mut self, bytes: &[u8]) -> Sym {
        let h = sym_hash(bytes);
        if let Some(id) = self.loaded(bytes, h) { return id; }
        match std::str::from_utf8(bytes) {
            Ok(s) => self.insert_unloaded(s, h),
            Err(_) => self.intern("?"),
        }
    }

    fn insert_unloaded(&mut self, s: &str, h: u64) -> Sym {
        let base = self.base();
        // Check the late table after testing exclusivity. The last reader
        // could have published this name just before dropping its clone.
        let flat = std::sync::Arc::get_mut(&mut self.flat);
        if let Some(id) = self.late.get(s, h) { return id; }
        let _mem = crate::memstat::tag(crate::memstat::Tag::Syms);
        let Some(flat) = flat else { return self.late.intern(s, h); };
        assert!(base + flat.len() < LATE_SYM as usize, "load-time symbol range");
        base as Sym + flat.insert(s, h)
    }

    fn base(&self) -> usize { self.image.as_ref().map_or(0, MappedSyms::len) }
    fn loaded(&self, s: &[u8], h: u64) -> Option<Sym> {
        self.image.as_ref().and_then(|m| m.get_with_hash(s, h))
            .or_else(|| self.flat.get_with_hash(s, h).map(|local| self.base() as Sym + local))
    }
    fn get_with_hash(&self, s: &str, h: u64) -> Option<Sym> {
        self.loaded(s.as_bytes(), h).or_else(|| self.late.get(s, h))
    }
    pub fn get(&self, s: &str) -> Option<Sym> { self.get_with_hash(s, sym_hash(s)) }
    pub fn str(&self, s: Sym) -> &str { self.try_str(s).unwrap_or("?") }
    pub fn try_str(&self, s: Sym) -> Option<&str> {
        if s >= LATE_SYM { return self.late.str((s - LATE_SYM) as usize); }
        let base = self.base();
        if (s as usize) < base { return Some(self.image.as_ref()?.str(s as usize)); }
        let local = s as usize - base;
        (local < self.flat.len()).then(|| self.flat.str(local))
    }
    /// Load-time names (not the late ones).
    pub fn len(&self) -> usize { self.base() + self.flat.len() }
    pub fn late_len(&self) -> usize { self.late.entries.len() }
    pub fn late_names(&self) -> impl ExactSizeIterator<Item = &str> + '_ {
        (0..self.late_len()).map(|i| self.late.str(i).expect("published late name"))
    }
    pub fn names(&self) -> impl Iterator<Item = &str> + '_ { (0..self.len() as Sym).map(|i| self.str(i)) }
    /// Load-time name count and owned heap storage for their three image sections.
    pub fn heap_bytes(&self) -> (usize, u64) {
        (self.len(), (self.flat.bytes.capacity() + (self.flat.offsets.capacity() + self.flat.table.capacity()) * 4) as u64)
    }
    /// Three image sections: string offsets, string bytes, lookup table.
    pub fn write_image<'a>(&'a self, image: &mut crate::image::Writer<'a>, id: u32) {
        let Some(mapped) = &self.image else {
            if self.flat.len() == 0 {
                image.add(id, &[0u32]);
                image.add(id + 1, &[] as &[u8]);
                image.add(id + 2, &[0u32; 2]);
            } else {
                image.add(id, &self.flat.offsets);
                image.add(id + 1, &self.flat.bytes);
                image.add(id + 2, &self.flat.table);
            }
            return;
        };
        if self.flat.len() == 0 {
            image.add_mapped(id, mapped.offsets);
            image.add_mapped(id + 1, mapped.bytes);
            image.add_mapped(id + 2, mapped.table);
            return;
        }

        // A restored prefix and a new suffix share one ID space on disk.
        let n = self.len();
        let wide = n >= COMPACT_SYM_LIMIT;
        let cap = if wide { (n * 2).next_power_of_two() } else { ((n * 4) / 3).max(n + 1).max(2) };
        let mut table = vec![0; if wide { cap * 2 } else { cap }];
        for (i, s) in self.names().enumerate() {
            FlatSyms::insert_slot(&mut table, wide, i as u32, sym_hash(s));
        }
        let base = *mapped.offsets.last().unwrap();
        let mut tail = Vec::new();
        for off in &self.flat.offsets[1..] {
            tail.extend_from_slice(&base.checked_add(*off).expect("symbol section size").to_ne_bytes());
        }
        image.add_mapped_prefix(id, mapped.offsets, tail);
        image.add_parts(id + 1, mapped.bytes, vec![&self.flat.bytes]);
        image.add_owned(id + 2, &table);
    }
    /// The certified image's names, in place: no string copies, no map build.
    pub fn from_image(image: &crate::image::Reader, k: usize, id: u32) -> Option<Self> {
        let offsets: &'static [u32] = image.slice(k, id)?;
        let bytes = image.bytes(k + 1, id + 1)?;
        let table: &'static [u32] = image.slice(k + 2, id + 2)?;
        if offsets.is_empty() || *offsets.last()? as usize != bytes.len() { return None; }
        let n = offsets.len() - 1;
        if n < COMPACT_SYM_LIMIT {
            if table.len() < 2 || table.len() <= n { return None; }
        } else if table.len() < 4 || !(table.len() / 2).is_power_of_two() || table.len() / 2 <= n {
            return None;
        }
        Some(Self { image: Some(MappedSyms { offsets, bytes, table }), ..Default::default() })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct DefId(pub u32);

pub const NO_DEF: DefId = DefId(u32::MAX);

/// Bit 31 clear: a skeleton definition, a dense index into `Program::defs`. Bit 31 set: a
/// definition inside a lazily parsed fn body (a closure, an anonymous or inline constant, an
/// async fn's body), keyed by its skeleton owner (bits 30..10) and its ordinal in the owner's
/// body (bits 9..0, the body walk's pre-order: the same in every run, whatever opens the body
/// first). Such definitions live in `Program::body_defs` (BodyDefSlab), made when the body is
/// opened (def_collector::ensure_body_defs), never in `Program::defs`. Only the version a file was
/// loaded as is lazily parsed (an edit's version parses every body: ParseSnapshot::parse_full), so
/// the owner and the ordinal name one definition for the program's life, whatever version the
/// owner is in now.
pub const BODY_DEF_BIT: u32 = 1 << 31;
pub const BODY_DEF_OWNER_SHIFT: u32 = 10;
pub const BODY_DEF_ORD_MASK: u32 = (1 << BODY_DEF_OWNER_SHIFT) - 1;
pub const BODY_DEF_MAX_OWNER: u32 = (1 << 21) - 1;
pub const BODY_DEF_MAX_ORD: u32 = BODY_DEF_ORD_MASK - 1;

impl DefId {
    #[inline]
    pub const fn is_body_local(self) -> bool {
        self.0 != u32::MAX && (self.0 & BODY_DEF_BIT) != 0
    }
    #[inline]
    pub const fn body_local(owner: DefId, ord: u16) -> Self {
        debug_assert!(!owner.is_body_local() && owner.0 <= BODY_DEF_MAX_OWNER);
        debug_assert!((ord as u32) <= BODY_DEF_MAX_ORD);
        Self(BODY_DEF_BIT | (owner.0 << BODY_DEF_OWNER_SHIFT) | (ord as u32))
    }
    #[inline]
    pub const fn body_owner(self) -> DefId {
        debug_assert!(self.is_body_local());
        DefId((self.0 & !BODY_DEF_BIT) >> BODY_DEF_OWNER_SHIFT)
    }
    #[inline]
    pub const fn body_ord(self) -> usize {
        debug_assert!(self.is_body_local());
        (self.0 & BODY_DEF_ORD_MASK) as usize
    }
    /// The skeleton definition this one is (itself), or lives in (a body-local one's owner).
    #[inline]
    pub const fn skeleton(self) -> DefId {
        if self.is_body_local() { self.body_owner() } else { self }
    }
}

/// The definitions of one lazily parsed fn body (def_collector::ensure_body_defs), by ordinal.
pub struct OwnerBodyDefs {
    /// the file version the body was walked in: the one its file was loaded as, which stays when
    /// an edit moves the owner to another (its closures live on in values and in old code). A
    /// reader of the owner's current body asks `Program::fn_is_lazy` first, or compares this.
    pub file: u32,
    pub defs: Box<[Def]>,
    /// parallel to `defs`
    pub nodes: Box<[NodeId]>,
    /// the ordinals that are repeat-expression counts (`[x; N]`)
    pub repeat_counts: Box<[u16]>,
    /// the body's legacy const generic calls (its children are body-local), when it has any
    pub legacy: Option<std::sync::Arc<crate::def_collector::LegacyOwner>>,
    /// what the body's collection reported (legacy const generic arguments, generic parameters
    /// in constants): the owner's typeck reports them
    pub errors: Box<[String]>,
}

impl OwnerBodyDefs {
    pub fn ord_of(&self, node: NodeId) -> Option<usize> {
        self.nodes.iter().position(|&n| n == node)
    }
}

const BODY_DEF_CHUNK: usize = 1024;
const BODY_DEF_CHUNKS: usize = (BODY_DEF_MAX_OWNER as usize + 1) / BODY_DEF_CHUNK;

type BodyDefChunk = [std::sync::OnceLock<Box<OwnerBodyDefs>>; BODY_DEF_CHUNK];

/// The opened bodies' definitions by owner: a fixed directory of chunks made on first use, each
/// a row of cells set once. A read is two acquire loads; a cell is published under `&self` and
/// reset only under `&mut self` (a recollection), so `&OwnerBodyDefs` lives as long as
/// the `&Program` it was read through. No lock, no unsafe.
pub struct BodyDefSlab {
    chunks: Box<[std::sync::OnceLock<Box<BodyDefChunk>>]>,
    /// Some cell may be set: false only while none is (set by `publish`, made exact again by the
    /// `&mut self` sweeps). An eager program never opens a body: every read answers at once.
    any: std::sync::atomic::AtomicBool,
}

impl Default for BodyDefSlab {
    fn default() -> Self {
        Self { chunks: (0..BODY_DEF_CHUNKS).map(|_| std::sync::OnceLock::new()).collect(), any: std::sync::atomic::AtomicBool::new(false) }
    }
}

impl BodyDefSlab {
    /// No body is open (a false answer may still find none).
    #[inline]
    pub fn is_empty(&self) -> bool {
        !self.any.load(std::sync::atomic::Ordering::Acquire)
    }

    #[inline]
    pub fn get(&self, owner: DefId) -> Option<&OwnerBodyDefs> {
        if self.is_empty() { return None; }
        let i = owner.0 as usize;
        self.chunks.get(i / BODY_DEF_CHUNK)?.get()?[i % BODY_DEF_CHUNK].get().map(|b| &**b)
    }

    /// The cell's value, `build`'s when it is still empty (several threads may build at once:
    /// a build is a function of the program, the first one published is everyone's).
    pub fn publish(&self, owner: DefId, built: Box<OwnerBodyDefs>) -> &OwnerBodyDefs {
        let i = owner.0 as usize;
        let chunk = self.chunks[i / BODY_DEF_CHUNK].get_or_init(|| Box::new(std::array::from_fn(|_| std::sync::OnceLock::new())));
        let b = &**chunk[i % BODY_DEF_CHUNK].get_or_init(|| built);
        // (after the cell: a reader that sees `any` sees the cell; this thread's later reads see both)
        self.any.store(true, std::sync::atomic::Ordering::Release);
        b
    }

    /// Make `any` exact again (under `&mut self`, after cells were taken).
    fn recount(&mut self) {
        let any = self.chunks.iter_mut().any(|c| c.get_mut().is_some_and(|ch| ch.iter().any(|x| x.get().is_some())));
        *self.any.get_mut() = any;
    }

    /// Drop `owner`'s body when it was walked in file version `file` (collected anew); a replaced
    /// version's stays.
    pub fn clear(&mut self, owner: DefId, file: u32) {
        let i = owner.0 as usize;
        if let Some(chunk) = self.chunks.get_mut(i / BODY_DEF_CHUNK).and_then(|c| c.get_mut()) {
            let cell = &mut chunk[i % BODY_DEF_CHUNK];
            if cell.get().is_some_and(|b| b.file == file) { let _ = cell.take(); }
        }
    }

    /// Drop the bodies of the owners from `first` on (their definitions went).
    pub fn truncate(&mut self, first: usize) {
        for (ci, chunk) in self.chunks.iter_mut().enumerate() {
            let Some(chunk) = chunk.get_mut() else { continue };
            for (k, cell) in chunk.iter_mut().enumerate() {
                if ci * BODY_DEF_CHUNK + k >= first { let _ = cell.take(); }
            }
        }
        self.recount();
    }

    pub fn retain(&mut self, mut keep: impl FnMut(DefId, &OwnerBodyDefs) -> bool) {
        for (ci, chunk) in self.chunks.iter_mut().enumerate() {
            let Some(chunk) = chunk.get_mut() else { continue };
            for (k, cell) in chunk.iter_mut().enumerate() {
                if cell.get().is_some_and(|b| !keep(DefId((ci * BODY_DEF_CHUNK + k) as u32), b)) { let _ = cell.take(); }
            }
        }
        self.recount();
    }

    /// The opened owners, ascending.
    pub fn owners(&self) -> impl Iterator<Item = (DefId, &OwnerBodyDefs)> + '_ {
        let chunks: &[std::sync::OnceLock<Box<BodyDefChunk>>] = if self.is_empty() { &[] } else { &self.chunks };
        chunks.iter().enumerate().filter_map(|(ci, c)| c.get().map(|c| (ci, c))).flat_map(|(ci, chunk)| {
            chunk.iter().enumerate().filter_map(move |(k, cell)| cell.get().map(|b| (DefId((ci * BODY_DEF_CHUNK + k) as u32), &**b)))
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Prim {
    Bool,
    Char,
    Str,
    I8,
    I16,
    I32,
    I64,
    I128,
    Isize,
    U8,
    U16,
    U32,
    U64,
    U128,
    Usize,
    F32,
    F64,
}

const INITIAL_NAMES: [&str; 7] = ["Self", "self", "super", "crate", "prelude", "core", "std"];

pub const PRIMS: [(&str, Prim); 17] = [
    ("bool", Prim::Bool),
    ("char", Prim::Char),
    ("str", Prim::Str),
    ("i8", Prim::I8),
    ("i16", Prim::I16),
    ("i32", Prim::I32),
    ("i64", Prim::I64),
    ("i128", Prim::I128),
    ("isize", Prim::Isize),
    ("u8", Prim::U8),
    ("u16", Prim::U16),
    ("u32", Prim::U32),
    ("u64", Prim::U64),
    ("u128", Prim::U128),
    ("usize", Prim::Usize),
    ("f32", Prim::F32),
    ("f64", Prim::F64),
];

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub enum DefKind {
    Mod,
    Fn,
    Struct,
    Union,
    Enum,
    Variant,
    Const,
    Static,
    Trait,
    Impl,
    TypeAlias,
    AssocFn,
    AssocConst,
    AssocTy,
    ForeignFn,
    ForeignStatic,
    ForeignTy,
    AnonConst,
    OpaqueTy,
    Closure,
    Field,
    MacroRules,
    Prim(Prim),
}

#[derive(Clone, Copy)]
pub struct Def {
    pub kind: DefKind,
    pub name: Sym,
    /// enclosing module (items), impl/trait (assoc items), enum (variants)
    pub parent: DefId,
    pub file: u32,
    pub item: ItemId,
    /// Mod: module index; Variant: variant index; Enum: variant list index;
    /// Impl: impl index; Trait: trait index
    pub sub: u32,
    pub is_pub: bool,
    pub krate: u32,
    /// module index whose scope resolves names used by this item
    pub scope: u32,
}

pub const IMPORT_PUB: u8 = 1;
pub const IMPORT_EXTERN: u8 = 2;
/// Single import with restricted visibility (`pub(crate)`, `pub(super)`, `pub(in path)`).
/// Its restricting module id is read through `Module::import_vis_get`.
pub const IMPORT_RESTRICTED: u8 = 4;
/// `Import::bound`: the namespaces this import bound, the injected prelude crate, an empty `{}` group
pub const BOUND_TYPES: u8 = 1;
pub const BOUND_VALUES: u8 = 2;
pub const BOUND_INJECTED: u8 = 4;
pub const BOUND_PREFIX_ONLY: u8 = 8;
/// the clash of this import with an earlier binding was reported (per namespace)
pub const CLASH_TYPES: u8 = 16;
pub const CLASH_VALUES: u8 = 32;
/// `use a::f::{self}`: only the type namespace of `f` (a module, enum or trait) is imported
pub const BOUND_SELF_ONLY: u8 = 64;
/// bound by a forced step of an import fixpoint run, or after one in that run
/// (`Program::import_fixpoint`): rustc leaves the import undetermined, or resolves it through one it does
pub const BOUND_SETTLED: u8 = 128;

const SYM_MAP_SMALL: usize = 8;

/// Most module namespaces are empty or contain only a few bindings.
#[derive(Clone, Debug, Default)]
pub struct SymMap(Option<Box<SymMapInner>>);

#[derive(Clone, Debug)]
enum SymMapInner {
    Small { len: u8, entries: [(Sym, DefId); SYM_MAP_SMALL] },
    Large(HashMap<Sym, DefId>),
}

pub enum SymMapIter<'a> {
    Small(std::slice::Iter<'a, (Sym, DefId)>),
    Large(std::collections::hash_map::Iter<'a, Sym, DefId>),
}

impl<'a> Iterator for SymMapIter<'a> {
    type Item = (&'a Sym, &'a DefId);
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Small(it) => it.next().map(|(k, v)| (k, v)),
            Self::Large(it) => it.next(),
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Small(it) => it.size_hint(),
            Self::Large(it) => it.size_hint(),
        }
    }
}
impl ExactSizeIterator for SymMapIter<'_> {}

impl SymMap {
    pub fn len(&self) -> usize {
        match self.0.as_deref() {
            None => 0,
            Some(SymMapInner::Small { len, .. }) => *len as usize,
            Some(SymMapInner::Large(m)) => m.len(),
        }
    }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    #[inline]
    pub fn get(&self, k: &Sym) -> Option<&DefId> {
        match self.0.as_deref()? {
            SymMapInner::Small { len, entries } => entries[..*len as usize].iter().find(|(key, _)| key == k).map(|(_, v)| v),
            SymMapInner::Large(m) => m.get(k),
        }
    }
    #[inline]
    pub fn contains_key(&self, k: &Sym) -> bool { self.get(k).is_some() }

    pub fn insert(&mut self, k: Sym, v: DefId) -> Option<DefId> {
        let inner = self.0.get_or_insert_with(|| Box::new(SymMapInner::Small { len: 0, entries: [(0, NO_DEF); SYM_MAP_SMALL] }));
        let (len, entries) = match inner.as_mut() {
            SymMapInner::Large(m) => return m.insert(k, v),
            SymMapInner::Small { len, entries } => (len, entries),
        };
        let used = *len as usize;
        if let Some((_, old)) = entries[..used].iter_mut().find(|(key, _)| *key == k) {
            return Some(std::mem::replace(old, v));
        }
        if used < SYM_MAP_SMALL {
            entries[used] = (k, v);
            *len += 1;
        } else {
            let mut large = HashMap::with_capacity_and_hasher(2 * SYM_MAP_SMALL, Default::default());
            large.extend(entries.iter().copied());
            large.insert(k, v);
            **inner = SymMapInner::Large(large);
        }
        None
    }

    pub fn remove(&mut self, k: &Sym) -> Option<DefId> {
        let (old, empty) = match self.0.as_deref_mut()? {
            SymMapInner::Small { len, entries } => {
                let at = entries[..*len as usize].iter().position(|(key, _)| key == k)?;
                let old = entries[at].1;
                *len -= 1;
                entries[at] = entries[*len as usize];
                (old, *len == 0)
            }
            SymMapInner::Large(m) => (m.remove(k)?, m.is_empty()),
        };
        if empty { self.clear(); }
        Some(old)
    }

    pub fn clear(&mut self) { self.0 = None; }
    pub fn reserve(&mut self, n: usize) {
        if let Some(SymMapInner::Large(m)) = self.0.as_deref_mut() {
            m.reserve(n);
        } else if self.len() + n > SYM_MAP_SMALL {
            let mut large = HashMap::with_capacity_and_hasher(self.len() + n, Default::default());
            large.extend(self.iter().map(|(&k, &v)| (k, v)));
            self.0 = Some(Box::new(SymMapInner::Large(large)));
        }
    }
    pub fn iter(&self) -> SymMapIter<'_> {
        match self.0.as_deref() {
            None => SymMapIter::Small([].iter()),
            Some(SymMapInner::Small { len, entries }) => SymMapIter::Small(entries[..*len as usize].iter()),
            Some(SymMapInner::Large(m)) => SymMapIter::Large(m.iter()),
        }
    }
    pub fn keys(&self) -> impl Iterator<Item = &Sym> { self.iter().map(|(k, _)| k) }
    pub fn values(&self) -> impl Iterator<Item = &DefId> { self.iter().map(|(_, v)| v) }
    pub fn heap_bytes(&self) -> usize {
        let Some(inner) = self.0.as_deref() else { return 0 };
        std::mem::size_of::<SymMapInner>() + match inner {
            SymMapInner::Small { .. } => 0,
            SymMapInner::Large(m) => m.capacity() * 9,
        }
    }
}

impl<'a> IntoIterator for &'a SymMap {
    type Item = (&'a Sym, &'a DefId);
    type IntoIter = SymMapIter<'a>;
    fn into_iter(self) -> Self::IntoIter { self.iter() }
}
impl std::ops::Index<&Sym> for SymMap {
    type Output = DefId;
    fn index(&self, k: &Sym) -> &DefId { self.get(k).expect("no entry found for key") }
}
impl PartialEq for SymMap {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().all(|(k, v)| other.get(k) == Some(v))
    }
}
impl Eq for SymMap {}

#[derive(Default)]
struct ModExtra {
    macros: SymMap,
    /// Glob target and visibility (None for pub, otherwise the restricting module).
    globs: Vec<(DefId, BindVis)>,
    /// Traits imported as _ (in scope for method calls, no name).
    anon_traits: Vec<(DefId, bool)>,
    /// Single import flags keyed by (name, type namespace).
    import_pub: HashMap<(Sym, bool), u8>,
    /// Restricting module of each single import carrying IMPORT_RESTRICTED.
    import_vis: HashMap<(Sym, bool), u32>,
}

pub struct Module {
    pub def: DefId,
    /// The named module that self/super refer to.
    pub normal: u32,
    pub krate: u32,
    pub file: u32,
    /// Lexical parent for anonymous block modules (lookups fall through).
    pub lexical_parent: Option<u32>,
    pub parent_mod: Option<u32>,
    pub types: SymMap,
    pub values: SymMap,
    extra: Option<Box<ModExtra>>,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<SymMap>() == 8);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Module>() == 56);
const _: () = assert!(std::mem::size_of::<Module>() <= 64);
const _: () = assert!(std::mem::size_of::<Module>() <= 72);

const EMPTY_SYM_MAP: SymMap = SymMap(None);

impl Module {
    #[inline]
    pub fn macros(&self) -> &SymMap { self.extra.as_deref().map_or(&EMPTY_SYM_MAP, |e| &e.macros) }
    #[inline]
    pub fn macros_mut(&mut self) -> &mut SymMap { &mut self.extra.get_or_insert_with(Default::default).macros }
    #[inline]
    pub fn globs(&self) -> &[(DefId, BindVis)] { self.extra.as_deref().map_or(&[], |e| &e.globs) }
    #[inline]
    pub fn globs_mut(&mut self) -> &mut Vec<(DefId, BindVis)> { &mut self.extra.get_or_insert_with(Default::default).globs }
    #[inline]
    pub fn anon_traits(&self) -> &[(DefId, bool)] { self.extra.as_deref().map_or(&[], |e| &e.anon_traits) }
    #[inline]
    pub fn anon_traits_mut(&mut self) -> &mut Vec<(DefId, bool)> { &mut self.extra.get_or_insert_with(Default::default).anon_traits }
    #[inline]
    pub fn import_pub_get(&self, k: &(Sym, bool)) -> Option<u8> { self.extra.as_deref()?.import_pub.get(k).copied() }
    #[inline]
    pub fn has_import_pub(&self, k: &(Sym, bool)) -> bool { self.import_pub_get(k).is_some() }
    #[inline]
    pub fn import_vis_get(&self, k: &(Sym, bool)) -> Option<u32> { self.extra.as_deref()?.import_vis.get(k).copied() }

    pub fn set_import_pub(&mut self, k: (Sym, bool), flags: u8, vis: Option<u32>) {
        let e = self.extra.get_or_insert_with(Default::default);
        e.import_pub.insert(k, flags);
        if let Some(v) = vis { e.import_vis.insert(k, v); } else { e.import_vis.remove(&k); }
    }

    fn remove_import(&mut self, k: &(Sym, bool)) -> (u8, Option<u32>) {
        let Some(e) = self.extra.as_mut() else { return (0, None) };
        (e.import_pub.remove(k).unwrap_or(0), e.import_vis.remove(k))
    }

    pub fn heap_bytes(&self) -> u64 {
        let mut bytes = self.types.heap_bytes() + self.values.heap_bytes();
        if let Some(e) = &self.extra {
            bytes += std::mem::size_of::<ModExtra>() + e.macros.heap_bytes()
                + e.globs.capacity() * std::mem::size_of::<(DefId, BindVis)>()
                + e.anon_traits.capacity() * std::mem::size_of::<(DefId, bool)>()
                + e.import_pub.capacity() * (std::mem::size_of::<((Sym, bool), u8)>() + 1)
                + e.import_vis.capacity() * (std::mem::size_of::<((Sym, bool), u32)>() + 1);
        }
        bytes as u64
    }
}

/// How good an import path is to suggest: this crate's, then std's facade, then other crates',
/// then alloc / core (rustc shows std's paths for their items); shorter first.
fn path_rank(p: &str) -> (u8, usize) {
    let root = p.split("::").next().unwrap_or("");
    let r = match root {
        "crate" => 0,
        "std" => 1,
        "alloc" => 3,
        "core" => 4,
        _ => 2,
    };
    (r, p.matches("::").count())
}

/// Where a written-back `use` goes: after the file's leading comments, doc comments and inner
/// attributes (`#![..]`), at the start of a line.
fn use_insert_pos(src: &[u8]) -> u32 {
    let mut i = 0usize;
    loop {
        let start = i;
        while i < src.len() && (src[i] == b' ' || src[i] == b'\t' || src[i] == b'\r' || src[i] == b'\n') {
            i += 1;
        }
        if src[i..].starts_with(b"//") {
            while i < src.len() && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if src[i..].starts_with(b"/*") {
            if let Some(e) = src[i + 2..].windows(2).position(|w| w == b"*/") {
                i += e + 4;
                continue;
            }
        }
        if src[i..].starts_with(b"#![") {
            let mut d = 0i32;
            while i < src.len() {
                match src[i] {
                    b'[' => d += 1,
                    b']' => {
                        d -= 1;
                        if d == 0 {
                            i += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            continue;
        }
        // back to the start of the line of the first real token
        let mut p = i;
        while p > 0 && src[p - 1] != b'\n' {
            p -= 1;
        }
        let _ = start;
        return p as u32;
    }
}

/// Visibility of a binding as seen through glob imports (rustc ty::Visibility): None is
/// public, Some(m) is restricted to module m and its descendants.
pub type BindVis = Option<u32>;

pub struct ImplData {
    pub def: DefId,
    pub file: u32,
    pub item: ItemId,
    pub module: u32,
    pub items: Vec<DefId>,
}

/// What `Program::unbind_use` took out of one import (for `rebind_use`).
pub struct UseUndo {
    index: usize,
    module: u32,
    bind: Option<Sym>,
    done: bool,
    glob: bool,
    bound: u8,
    gone: Vec<(bool, Sym, DefId, u8, Option<u32>)>,
}

pub struct Import {
    pub module: u32,
    pub global: bool,
    pub segs: Vec<(SegKind, Sym)>,
    /// binding name (None for globs)
    pub bind: Option<Sym>,
    pub glob: bool,
    pub is_pub: bool,
    pub done: bool,
    pub file: u32,
    pub pos: u32,
    /// `extern crate` (not `use`)
    pub ext: bool,
    /// namespaces this import has bound so far (bit 0 types, bit 1 values)
    pub bound: u8,
}

/// Module indexes of the std prelude (Program::prelude_ids).
struct PreludeIds {
    base: u32,
    /// rust_2015, rust_2018, rust_2021, rust_2024 (the base module where one is missing)
    editions: [u32; 4],
}

pub struct CrateInfo {
    pub name: Sym,
    pub root_mod: u32,
    pub edition: u16,
    /// Read once from the root attributes at load (and refreshed on root replacement).
    pub recursion_limit: usize,
    /// (extern name, crate index)
    pub deps: Vec<(Sym, u32)>,
    pub cfg: CfgSet,
    /// a proc-macro crate: other crates see only its macros (rustc exports nothing else)
    pub proc_macro: bool,
    /// a binary target: the check requires its `main`
    pub is_bin: bool,
    /// built with `--test` (libtest's main): the check requires no main of it
    pub harness: bool,
    /// the crate's errors are reported (set by the check for its checked crates, by a run for its
    /// app's crates): validation-only checks run for it and for no other crate
    pub validate: bool,
    /// a provided crate (rustc built it into the loader and `makepad run` binds it): rustc lays
    /// its types out, so none of them takes the live layout, wherever the crate's sources are
    /// (an edit of one rebuilds makepad, it is never patched in place). Set when the unit binds it.
    pub rustc_laid: bool,
    /// relaxed-Rust features this crate opts in to (relaxed.rs; empty = strict), read on first
    /// use (only a relaxable error or the borrow checker asks; strict programs never read it)
    relaxed: std::sync::OnceLock<Vec<String>>,
    /// its package's `export-opt-level` (unitgraph.rs), read on first use (a web export asks)
    export_opt_level: std::sync::OnceLock<Option<u8>>,
    /// the crate's `#![feature(..)]` declarations, read on first use (the check's gates)
    features: std::sync::OnceLock<crate::features::Features>,
    /// the crates whose impls this crate's solver sees (`Program::crate_sees`), a bitset over crate
    /// indices, built on first use: deps are fixed at load and name only earlier crates
    impl_view: std::sync::OnceLock<Box<[u64]>>,
    /// the crate's root source file (for its manifest)
    root_path: String,
    pub context: std::sync::Arc<crate::source_context::Context>,
    /// the crate's graph node environment (crates::CrateEnv), which its files' parses read
    /// (FileCtx::env); None: the crate is known by its name alone. Always the live graph's: a
    /// restored crate takes its own from Program::set_crate_env, never from an image.
    env: Option<std::sync::Arc<crate::crates::CrateEnv>>,
}

fn recursion_limit(file: &ParsedFile) -> usize {
    crate::solver_work::count(crate::solver_work::RECURSION_SCANS);
    for attr in &file.ast.root_attrs {
        if attr.toks.hi == attr.toks.lo + 3 && file.tok_text(attr.toks.lo) == "recursion_limit"
            && file.tok_text(attr.toks.lo + 1) == "=" {
            if let Ok(limit) = file.tok_text(attr.toks.lo + 2).trim_matches('"').parse() { return limit; }
        }
    }
    128
}

impl CrateInfo {
    /// rustc `tcx.crate_name(krate)`: the root's `#![crate_name = ".."]` when it has one (rustc_session
    /// output.rs find_crate_name: the attribute names a crate built without `--crate-name`; with it, the two
    /// must agree), else the name the crate was loaded under. Read from the root attributes on each call:
    /// only rustc's crate-name special cases ask.
    pub fn crate_name<'p>(&'p self, prog: &'p Program) -> std::borrow::Cow<'p, str> {
        let file = &prog.files[prog.mods[self.root_mod as usize].file as usize];
        for attr in &file.ast.root_attrs {
            if attr.toks.hi == attr.toks.lo + 3 && file.tok_text(attr.toks.lo) == "crate_name" && file.tok_text(attr.toks.lo + 1) == "="
                && matches!(file.tok(attr.toks.lo + 2).kind, crate::lexer::T::Str | crate::lexer::T::RawStr) {
                return std::borrow::Cow::Owned(crate::lit::unescape_str(file.tok_text(attr.toks.lo + 2)));
            }
        }
        std::borrow::Cow::Borrowed(crate::crates::base_crate_name(prog.syms.str(self.name)))
    }

    /// The crate's `#![feature(..)]` declarations.
    pub fn features(&self, prog: &Program) -> &crate::features::Features {
        self.features.get_or_init(|| crate::features::Features::read(prog, prog.mods[self.root_mod as usize].file, &self.cfg))
    }

    /// the crate's root source file
    pub fn root_path(&self) -> &str {
        &self.root_path
    }
    /// The crate's graph node environment (None: the crate is known by its name alone).
    pub fn env(&self) -> Option<&std::sync::Arc<crate::crates::CrateEnv>> {
        self.env.as_ref()
    }
    /// The crate's graph node identity (crates::CrateEnv::node).
    pub fn node(&self) -> Option<u128> {
        self.env.as_ref().map(|e| e.node())
    }
    /// The opt-level its package's manifest gives its code in a web export
    /// (`[package.metadata.relax] export-opt-level`; None: the export's default).
    pub fn export_opt_level(&self) -> Option<u8> {
        *self.export_opt_level.get_or_init(|| crate::unitgraph::export_opt_level(&crate::unitgraph::manifest_dir_of(&self.root_path)))
    }
    /// The relaxed-Rust features this crate opts in to (std crates: none).
    pub fn relaxed(&self, prog: &Program) -> &[String] {
        self.relaxed.get_or_init(|| {
            if matches!(prog.syms.str(self.name), "core" | "alloc" | "std" | "proc_macro") {
                Vec::new()
            } else {
                crate::relaxed::crate_features(&prog.session.options, &self.root_path)
            }
        })
    }
}

/// Reverse edges for post-boot import resolution. These are indexes of the existing
/// import/glob/wait graph, not lookup caches. Bulk resolution discards them; a
/// restored collected image builds them once on its first deferred load.
#[derive(Default)]
struct LoadGraph {
    globs: HashMap<u32, crate::fxhash::HashSet<u32>>,
    lexical: HashMap<u32, Vec<u32>>,
    stops: HashMap<usize, u32>,
    at_stop: HashMap<u32, crate::fxhash::HashSet<usize>>,
    waiters: HashMap<u32, crate::fxhash::HashSet<u32>>,
    modules: usize,
}

impl LoadGraph {
    fn stop(&mut self, i: usize, stop: Option<u32>) {
        if let Some(old) = self.stops.remove(&i) {
            if let Some(v) = self.at_stop.get_mut(&old) {
                v.remove(&i);
            }
        }
        if let Some(stop) = stop {
            self.stops.insert(i, stop);
            self.at_stop.entry(stop).or_default().insert(i);
        }
    }

    fn glob_closure(&self, seeds: impl IntoIterator<Item = u32>) -> crate::fxhash::HashSet<u32> {
        let mut found = crate::fxhash::HashSet::default();
        let mut todo: Vec<_> = seeds.into_iter().collect();
        while let Some(m) = todo.pop() {
            if !found.insert(m) {
                continue;
            }
            if let Some(v) = self.globs.get(&m) {
                todo.extend(v);
            }
            if let Some(v) = self.lexical.get(&m) {
                todo.extend(v);
            }
        }
        found
    }
}

/// Filter using MemoMap's safe snapshot API. The exclusive Program borrow excludes
/// readers, so replacing a table also frees its retired storage. No lookup is redone.
fn retain_load_memos<K: Clone + std::hash::Hash + Eq, V: Clone>(
    cache: &mut crate::conc::MemoMap<K, V>,
    mut keep: impl FnMut(&K, &V) -> bool,
) -> (usize, usize) {
    let mut entries = cache.snapshot();
    let before = entries.len();
    entries.retain(|k, v| keep(k, v));
    let kept = entries.len();
    if kept != before {
        *cache = cache.empty_like();
        for (k, v) in entries {
            cache.insert(k, v);
        }
    }
    (kept, before - kept)
}

/// Buckets (log2) of the per-(module, name) memos, `scope_cache` and `glob_cache`: a body check
/// of a big workspace fills each with ~1M entries (a large app: 0.88M and 0.98M), and a chain longer
/// than a node or two is a cache miss per node on every lookup. 8 MB of buckets each, in zeroed
/// pages that stay untouched until a bucket is used.
const NAME_MEMO_BITS: u32 = 20;

pub struct Program {
    codedb: Option<std::sync::Arc<dyn crate::codedb_front::FrontCodeDbReader>>,
    collected_starts: Vec<collected::Start>,
    pub session: std::sync::Arc<crate::Session>,
    /// Stable authored source IDs, shared with preload/lowering workers for this load.
    pub sources: std::sync::Arc<crate::source::SourceRegistry>,
    pub demand_plan: Option<std::sync::Arc<crate::preload::DemandPlan>>,
    pub load_recipe: Vec<crate::preload::PreCrate>,
    /// the crates' graph node environments by preload key (set_crate_env): each preload hands
    /// its crates theirs
    crate_envs: crate::fxhash::HashMap<crate::preload::CrateKey, std::sync::Arc<crate::crates::CrateEnv>>,
    pub module_probes: Vec<(String, bool)>,
    /// `mod name;` without `#[path]` that found `name.rs`: (file, item position, krate, the `name/mod.rs` alternative)
    /// -- a check reports E0761 when that exists too (rustc default_submod_path)
    /// per module being collected: the folder its `mod x;` items resolve in and whether that
    /// folder is the module file's own (rustc ModuleData::dir_path / DirOwnership); the modules
    /// of a fn body's blocks take their enclosing module's
    mod_dirs: crate::fxhash::HashMap<u32, (String, bool)>,
    source_versions: HashMap<u32, std::sync::Arc<crate::source_context::Context>>,
    /// Files committed by a live edit (commit_version). Their parse is eager (ParseSnapshot::
    /// parse_full), so their expression and block ids differ from a boot parse of the same
    /// text (declarations, then the skipped bodies' part, then generated bodies): the code
    /// cache never keys or resolves closures, sites or positions through them.
    edit_versions: Vec<u32>,
    /// Per boot file a live edit gave a version: the version current now (a refused or rolled
    /// back version is not), and per committed version the boot file it is a version of.
    edit_current: HashMap<u32, u32>,
    edit_boot: HashMap<u32, u32>,
    /// Committed files used only during a warm checker crate recollection: per path, each
    /// module path it is loaded under and that module's version.
    check_files: Option<std::collections::HashMap<String, Vec<(String, u32)>>>,
    parse_reuse: HashMap<u32, std::sync::Arc<crate::parse_work::Reuse>>,
    /// files read and lexed by the macro prescan, consumed by load_file
    pub prelexed: HashMap<String, (Vec<u8>, Vec<crate::lexer::Tok>, Vec<crate::lexer::LazyBodyTok>)>,
    /// glob lookups after import resolution: (module, name, type ns) -> result, with the import
    /// uses the lookup went through (`MemoUses`) and the names it missed (`MemoMisses`)
    pub glob_cache: crate::conc::MemoMap<(u32, Sym, bool), (Option<(DefId, BindVis)>, MemoUses, MemoMisses)>,
    /// `glob_ambiguity` answers once imports are resolved: (module, name, namespace, used from, skip_direct)
    pub glob_amb_cache: crate::conc::MemoMap<(u32, Sym, bool, bool), u8>,
    /// precise lookups of a name in a glob's module (what `glob_ambiguity` compares) once imports are resolved
    pub glob_prec_cache: crate::conc::MemoMap<(u32, Sym, bool), Option<(DefId, BindVis)>>,
    /// The module bindings `define` replaced with another item of the same name in the same
    /// namespace (a duplicate, E0428), by the def that replaced them: (module, type namespace,
    /// name, the def it was). When that def is unbound (a refused live edit's added item), the
    /// live def it displaced has the name again (`unbind_defs`).
    displaced: HashMap<DefId, Vec<(u32, bool, Sym, DefId)>>,
    /// the crates being checked (`makepad check`): the only ones whose paths are privacy-checked
    pub own_crates: Vec<bool>,
    pub(crate) verified_pre_defs: usize,
    pub(crate) file_pre_defs: HashMap<u32, crate::def_collector::PreFile>,
    pub(crate) rsim_ext_cache: HashMap<u32, std::sync::Arc<rsim::ExtTable>>,
    /// rustc's glob ambiguities in the checked crates (the import replay, program/rsim.rs):
    /// (module, name, type namespace) -> 1 an error, 2 the lint `ambiguous_glob_imports`, for what a
    /// use finds (bits 0-1) and for the module's glob declaration (bits 2-3); bit 4: the module
    /// binds the name itself (rsim.rs `ambiguity_table`)
    pub sim_ambiguity: Option<HashMap<(u32, Sym, bool), u8>>,
    /// the crates the import replay covered (`run_import_sim`'s own): `sim_ambiguity` answers for
    /// their modules; every other module's ambiguities are read from its globs (privacy.rs
    /// `glob_ambiguity_in`), as rustc reads a finished crate's from its metadata
    pub sim_own: Vec<bool>,
    /// what the replay reported, until the check emits it
    pub sim_diags: Option<Vec<SimDiag>>,
    /// the import replay's macro namespace of the checked modules (rsim.rs `macro_table`)
    pub sim_macros: Option<HashMap<(u32, Sym), rsim::MacBinding>>,
    /// lexical lookups (`lookup_in_scope`) once imports are resolved: (module, name, ns_type);
    /// cleared whenever a binding is defined or imports are resolved again; with the import uses
    /// the lookup went through (`MemoUses`)
    pub scope_cache: crate::conc::MemoMap<(u32, Sym, bool), (Option<DefId>, MemoUses)>,
    /// the import bindings (module, bound name, type namespace) and the glob imports (module,
    /// glob target) a name resolution went through (rustc_resolve `record_use`); recorded only
    /// while `record_import_uses` is on (`makepad check`)
    import_used: relax_session::sync::Mutex<crate::fxhash::HashSet<(u32, Sym, bool)>>,
    /// the stretch of `record_import_uses` this program was made in (RECORD_STRETCH), None when
    /// it was off then: its uses are whole only while that stretch lasts (`import_uses_recorded`)
    uses_stretch: Option<u64>,
    glob_used: relax_session::sync::Mutex<crate::fxhash::HashSet<(u32, DefId)>>,
    /// extern prelude entries (crate, name) a path resolved through (recorded like `import_used`)
    extern_used: relax_session::sync::Mutex<crate::fxhash::HashSet<(u32, Sym)>>,
    /// the per-occurrence memo tables (scope lookups, path segments) are filled only once
    /// bodies are being checked: during collection nearly every lookup is unique, and a memo
    /// would cost more than it saves (set by jit::Unit::new)
    pub body_memos: std::sync::atomic::AtomicBool,
    /// traits each module's scope binds, with visibility (after import resolution)
    trait_bind_cache: crate::conc::MemoMap<u32, std::sync::Arc<Vec<TraitBinding>>>,
    /// imports are resolved (glob results no longer change)
    pub imports_done: bool,
    /// Rust file selection: imports left unresolved because their lookup stops in
    /// a skipped module (or one that depends on such an import), with the name
    /// each would bind (None: a glob). Used only by RELAX_LAZY_VERIFY.
    pub deferred_imports: Vec<(u32, Option<Sym>)>,
    /// Rust file selection: modules whose file was skipped -> (file, its children's directory,
    /// is a mod.rs). load_deferred_module loads one after boot.
    pub skipped_files: HashMap<u32, (String, String, bool)>,
    /// After boot: a lookup that misses in one of these modules may be missing a deferred
    /// module's names. module -> the skipped modules it waits on (itself when skipped).
    deferred_waits: HashMap<u32, Vec<u32>>,
    /// After boot: a deferred (non-glob) import's binding -> the skipped modules its lookup
    /// stopped in. A miss of exactly that name loads them whatever their outlines bind.
    deferred_binds: HashMap<(u32, Sym), Vec<u32>>,
    /// (module, glob target) -> the import that made the glob: a module's globs are searched in
    /// their imports' source order, whatever order the import passes resolved them in (under
    /// lazy loading that order depends on what was loaded; two globs binding one name must not
    /// change meaning with it).
    glob_import: HashMap<(u32, DefId), u32>,
    /// imports by the module they are in (built by resolve_imports_fixpoint)
    imports_of_module: HashMap<u32, Vec<u32>>,
    /// The import fixpoint stalled: an import that found one namespace while a glob it
    /// looks through is still open takes what it found (resolve_imports_passes).
    import_settle: bool,
    /// The imports the last import fixpoint run found to fail whatever the others bind: they make
    /// no name wait (`import_waits`).
    import_failed: crate::fxhash::HashSet<u32>,
    load_graph: Option<LoadGraph>,
    /// module path of the file being loaded (`module_path!()`)
    pub cur_mod_path: String,
    /// the module files being loaded, outermost first (rustc_expand circular module check)
    pub module_load_stack: Vec<String>,
    /// `macro_rules!` definitions seen so far (files parse in load order)
    pub macros: crate::collected::Deferred<std::sync::Arc<crate::macros::MacroTable>>,
    /// per crate root: what the preload found (macro definitions, files; preload.rs)
    ahead: HashMap<crate::preload::CrateKey, u32>,
    /// the preload's parse workers and the files submitted to them not yet loaded
    pool: Option<std::sync::Arc<crate::preload::Pool>>,
    pool_workers: Vec<std::thread::JoinHandle<()>>,
    /// the symbol of each of the pool's LoadNames numbers (NO_SYM: not interned yet)
    load_syms: Vec<Sym>,
    foreign_walks: crate::macros::ForeignWalks,
    pending: std::collections::HashSet<(u32, String)>,
    /// preload index of the crate being loaded
    cur_ahead: u32,
    cur_image: bool,
    /// per file: the body blocks with items below them (FilePrep::blocks), for collect
    file_blocks: crate::collected::ImageVec<BodyBlocks>,
    /// Exact loader metadata, encoded immediately to avoid retaining macro-table snapshots.
    pub front_ahead: Vec<Vec<u8>>,
    pub front_graph: Option<crate::crate_image::GraphRecipe>,
    pub front_restored: Vec<bool>,
    /// per crate: its dependencies as preloaded (Pool::dep_names), for its crate image
    pub front_dep_names: Vec<Vec<(String, String)>>,
    pub front_probes: Vec<Vec<(String, bool)>>,
    pub front_files: Vec<(u32, usize, Vec<u8>)>,
    /// Fragments expanded from already-recorded item macro calls. Their
    /// authored inputs and macro definitions belong to the ordinary files;
    /// replay them after loading an image, rather than treating their partial
    /// source buffers as additional files on disk.
    pub front_macro_fragments: crate::fxhash::HashSet<usize>,
    pub record_front: bool,
    /// Writes each published file's image and maps its arrays from it (ImageSink::file; None:
    /// files stay on the heap).
    pub front_sink: Option<std::sync::Arc<dyn crate::parser::ImageSink>>,
    /// lines of the loaded files (with expansion text)
    pub lines_loaded: usize,
    /// The files the boot loaded (they come first; the post-boot loader appends the files the
    /// lazy selection skipped). The crate interfaces of the code cache cover these, so a
    /// collected program restored with every file loaded keeps the boot's interfaces.
    pub boot_files: usize,
    /// Dependency check summaries observed for an exact set of immutable front images.
    /// Crates outside the original check selection have no recorded summary.
    pub boot_check_extras: std::sync::OnceLock<Vec<(u128, Option<u128>)>>,
    /// Prefix of `boot_check_extras` retained across a partial collected restore so unchanged
    /// dependency crates avoid re-scanning while `boot_check_extras` records the full crate table.
    pub boot_check_extras_prefix: std::sync::OnceLock<Vec<(u128, Option<u128>)>>,
    /// Encoded per-crate `CrateFacts` keyed by immutable front-image inputs, persisted across
    /// collected restores so partial restores avoid rescanning unchanged crates for `#[track_caller]`.
    pub boot_crate_facts: std::sync::Mutex<Vec<(u128, Vec<u8>)>>,
    /// The static defs with a `#[link_section]` among the first `.0` defs (relax-compiler
    /// sections.rs: the constructor tables are found in these; defs added since are scanned).
    pub section_statics: std::sync::OnceLock<(usize, Vec<DefId>)>,
    exec_profile_files: std::sync::OnceLock<crate::conc::MemoMap<u32, std::sync::Arc<crate::exec_profile::File>>>,
    pub syms: Interner,
    /// shared with the proc-macro world for std files (SHARED_STD)
    pub files: Vec<std::sync::Arc<ParsedFile>>,
    /// the proc-macro world's program: its core/alloc/std files come from the program's load
    /// (SHARED_STD) when that load runs
    /// The target's pointer width in bytes: 4 for the wasm32 web target, else 8 (a proc-macro
    /// world runs on this machine: always 8).
    pub ptr_bytes: u32,
    pub std_from_shared: bool,
    /// the std crates include core::simd / std::simd (relax_portable_simd; `std_simd_wanted`)
    pub std_simd: bool,
    /// the program's profile has overflow checks (its root crate's cfg(overflow_checks)): the std
    /// crates are compiled with relax_overflow_checks, which their code that inherits the
    /// program's checks follows (rustc's `#[rustc_inherit_overflow_checks]`)
    pub std_overflow_checks: bool,
    /// item-level macro calls no macro resolved at their parse (file, item, module, dir, mod_rs): expanded
    /// again once the crate is loaded (expand_pending: rustc's resolve/expand fixpoint for
    /// macros an expansion in a later file defines or imports), else errors
    pending_macs: Vec<(u32, ItemId, u32, String, bool)>,
    /// `global_asm!` items (unless `--no-asm`): (file, item, module), assembled and placed when
    /// the program's code is set up (compiler global_asm.rs)
    pub global_asms: Vec<(u32, ItemId, u32)>,
    /// files whose lazily parsed part has its identifiers interned here (part_idents)
    part_interned: relax_session::sync::Mutex<crate::fxhash::HashSet<(u32, u32)>>,
    pub file_paths: Vec<String>,
    pub file_crate: Vec<u32>,
    pub crates: Vec<CrateInfo>,
    pub defs: crate::arena::Arena<Def>,
    pub mods: crate::collected::ImageVec<Module>,
    pub variants: crate::collected::ImageVec<Vec<DefId>>,
    pub impls: crate::collected::ImageVec<ImplData>,
    pub traits: crate::collected::ImageVec<Vec<DefId>>,
    pub imports: crate::collected::ImageVec<Import>,
    /// (file, block) -> anonymous module holding the block's items
    pub block_mods: crate::collected::ImageMap<(u32, u32), u32>,
    /// block module -> the fn (or assoc fn) whose body it is in (item paths: `main::Wrapper`)
    pub block_owner: crate::collected::ImageMap<u32, DefId>,
    /// (file, item) -> def
    pub item_defs: crate::collected::ImageMap<(u32, u32), DefId>,
    // Current ownership; old versions keep only entities not paired into the new file.
    /// Entities by file, for reloads. A restored program builds it on first use.
    reload: std::sync::OnceLock<ReloadFiles>,
    /// Hot reload: the defs the last commits gave items added inside a paired item's body
    /// (collect_new_body_blocks); the reload takes them (take_body_added) into the added defs
    /// the type context collects, as it collects every added item's
    body_added: Vec<DefId>,
    pub(crate) node_id_to_def_id: crate::collected::ImageMap<(u32, NodeId), DefId>,
    pub legacy_const_args: crate::collected::ImageMap<DefId, std::sync::Arc<crate::def_collector::LegacyOwner>>,
    pub(crate) legacy_const_attrs: std::sync::Arc<HashMap<DefId, Vec<u32>>>,
    declaration_versions: HashMap<u32, DeclarationState>,
    /// per file version: the import changes it made to the macro table (revert_version)
    import_versions: HashMap<u32, Vec<crate::macros::ImportEdit>>,
    /// the file version whose added items are being collected (add_items)
    adding_to: Option<u32>,
    /// the named modules live edits added (add_items: a new `mod x;` or `mod x { .. }`), in the
    /// order made: `edit_added_files` finds the files of theirs that are not boot files
    edit_mods: Vec<u32>,
    pub(crate) def_id_to_node_id: crate::collected::ImageMap<DefId, (u32, NodeId)>,
    pub impl_trait_in_trait_data: crate::collected::ImageMap<DefId, crate::assoc::ImplTraitInTraitData>,
    pub associated_types_for_impl_traits: crate::collected::ImageMap<DefId, Vec<DefId>>,
    pub opaque_to_rpitit: crate::collected::ImageMap<DefId, DefId>,
    pub opaque_types_defined_by: crate::collected::ImageMap<DefId, Vec<DefId>>,
    pub trait_item_def_id: crate::collected::ImageMap<DefId, DefId>,
    pub(crate) repeat_expr_counts: crate::collected::ImageSet<DefId>,
    pub(crate) collected_definitions: crate::collected::ImageSet<DefId>,
    /// Per collected owner: the call-path names its legacy const generic lowering would look
    /// up (def_collector::collect_definitions records them; an owner restored without them is
    /// walked). Not part of the collected image.
    pub(crate) legacy_call_names: crate::def_collector::LegacyCallNames,
    pub(crate) def_disambiguators: crate::collected::ImageMap<(DefId, DefKind, Option<Sym>), u32>,
    /// planned definitions whose rows the tables lack yet (def_collector::flush_new_defs)
    pub(crate) new_defs: crate::def_collector::NewDefs,
    /// the names of the unnamed constants, opaque types and closures, by their disambiguator
    pub(crate) anon_def_names: [Vec<Sym>; 3],
    pub(crate) child_definitions: crate::collected::ImageMap<(DefId, DefKind, Option<Sym>, u32), DefId>,
    /// The definitions of the opened lazily parsed fn bodies, by owner (body-local DefIds:
    /// BODY_DEF_BIT). Not part of the collected image: a body's are made again when it opens.
    pub body_defs: BodyDefSlab,
    /// Some file of the program has lazily parsed bodies (`ParsedFile::lazy`): false, no fn is
    /// lazy (`fn_is_lazy`) and the body-local lookups answer at once. Set by every load path
    /// that adds a file (`note_file`), made exact by `recount_lazy_files`.
    pub has_lazy_files: bool,
    /// legacy_callee_names of the current `legacy_const_attrs` (keyed by its Arc), for the
    /// bodies opened after collection
    legacy_names: relax_session::sync::Mutex<Option<(std::sync::Arc<HashMap<DefId, Vec<u32>>>, std::sync::Arc<crate::fxhash::HashSet<Sym>>)>>,
    /// What a retained collected prefix lost to the on-demand definitions it dropped
    /// (retain_collected_prefix): the suffix's resolve links and lowers it again. Not part of the image.
    pub(crate) collected_relink: Option<collected::Relink>,
    /// The retained definitions the declaration tables collect again after such a resolve:
    /// the methods whose signatures named a dropped item, and their traits.
    pub collected_recollect: Vec<DefId>,
    pub prim_defs: Vec<DefId>,
    /// index of the crate whose `prelude` module supplies the std prelude
    pub prelude_crate: Option<u32>,
    /// the std prelude's module and its four edition modules, found once (`prelude_ids`)
    prelude_ids: std::sync::OnceLock<PreludeIds>,
    /// per module: the traits in scope for method calls (computed on first use)
    trait_scope: crate::conc::MemoMap<u32, std::sync::Arc<crate::fxhash::HashSet<DefId>>>,
    pub errors: Vec<String>,
}

#[derive(Default)]
struct ReloadFiles {
    defs: HashMap<u32, Vec<u32>>,
    mods: HashMap<u32, Vec<u32>>,
}

/// Declaration results are version state, including signature-owned RPITITs.
/// The front writer is the sole publisher; readers cannot observe a half commit.
struct DeclarationState {
    macro_defs: (Vec<(usize, crate::macros::MacroRef)>, Vec<crate::macros::MacroRef>),
    legacy: HashMap<DefId, std::sync::Arc<crate::def_collector::LegacyOwner>>,
    // Lead decision 52 (R1): the crates whose owners a scoped declaration pass re-lowers
    // (lower_legacy_const_generics_in); None: every crate.
    visible: Option<Vec<bool>>,
    environment: Option<(std::sync::Arc<HashMap<DefId, Vec<u32>>>, AssocState)>,
    errors: Vec<String>,
}
struct AssocState {
    rpitit: HashMap<DefId, crate::assoc::ImplTraitInTraitData>,
    associated: HashMap<DefId, Vec<DefId>>,
    opaque: HashMap<DefId, DefId>,
    trait_items: HashMap<DefId, DefId>,
    /// (index, items) of the traits / impls saved: all of them, or only those of the visible crates
    traits: Vec<(usize, Vec<DefId>)>,
    impl_items: Vec<(usize, Vec<DefId>)>,
}
impl DeclarationState {
    fn save(prog: &Program, file: u32, body_only: bool, visible: Option<&[bool]>) -> Self {
        let sees = |d: DefId| visible.map_or(true, |v| v.get(prog.def(d).krate as usize).copied().unwrap_or(true));
        let mut legacy = HashMap::default();
        if body_only {
            for &d in prog.defs_in_file(file) {
                if let Some(result) = prog.legacy_const_args.get(&DefId(d)) { legacy.insert(DefId(d), result.clone()); }
            }
        } else if visible.is_some() {
            for d in prog.defs_in_visible_files(visible) {
                if let Some(result) = prog.legacy_const_args.get(&d) { legacy.insert(d, result.clone()); }
            }
        } else {
            for (&owner, result) in &prog.legacy_const_args { legacy.insert(owner, result.clone()); }
        }
        // A scoped pass (assoc::collect_in) rewrites only what belongs to the visible crates, so
        // that is all the rollback needs; the maps are filtered, the item lists of other crates'
        // traits and impls are not copied.
        let environment = if body_only { None } else { Some((prog.legacy_const_attrs.clone(), AssocState {
            rpitit: prog.impl_trait_in_trait_data.iter().filter(|(k, _)| sees(**k)).map(|(k, v)| (*k, v.clone())).collect(),
            associated: prog.associated_types_for_impl_traits.iter().filter(|(k, _)| sees(**k)).map(|(k, v)| (*k, v.clone())).collect(),
            opaque: prog.opaque_to_rpitit.iter().filter(|(k, _)| sees(**k)).map(|(k, v)| (*k, v.clone())).collect(),
            trait_items: prog.trait_item_def_id.iter().filter(|(k, _)| sees(**k)).map(|(k, v)| (*k, v.clone())).collect(),
            traits: prog.traits.iter().enumerate().filter(|(_, items)| visible.is_none() || items.first().is_some_and(|&m| sees(m))).map(|(i, items)| (i, items.clone())).collect(),
            impl_items: prog.impls.iter().enumerate().filter(|(_, im)| sees(im.def)).map(|(i, im)| (i, im.items.clone())).collect(),
        })) };
        Self { macro_defs: Default::default(), legacy, visible: visible.map(|v| v.to_vec()), environment, errors: prog.errors.clone() }
    }
    fn restore(self, prog: &mut Program) {
        let (removed, pushed) = self.macro_defs;
        if !removed.is_empty() || !pushed.is_empty() { std::sync::Arc::make_mut(&mut prog.macros).revert_file_defs(removed, &pushed); }
        for result in self.legacy.values() { crate::def_collector::restore_legacy_children(prog, result); }
        if let Some((attrs, assoc)) = self.environment {
            match &self.visible {
                Some(visible) => {
                    for d in prog.defs_in_visible_files(Some(visible)) { prog.legacy_const_args.remove(&d); }
                }
                None => prog.legacy_const_args.clear(),
            }
            prog.legacy_const_attrs = attrs;
            match &self.visible {
                Some(visible) => {
                    let defs = &prog.defs;
                    let seen = |d: &DefId| visible.get(defs[d.0 as usize].krate as usize).copied().unwrap_or(true);
                    prog.impl_trait_in_trait_data.retain(|d, _| !seen(d));
                    prog.associated_types_for_impl_traits.retain(|d, _| !seen(d));
                    prog.opaque_to_rpitit.retain(|d, _| !seen(d));
                    prog.trait_item_def_id.retain(|d, _| !seen(d));
                    prog.impl_trait_in_trait_data.extend(assoc.rpitit);
                    prog.associated_types_for_impl_traits.extend(assoc.associated);
                    prog.opaque_to_rpitit.extend(assoc.opaque);
                    prog.trait_item_def_id.extend(assoc.trait_items);
                }
                None => {
                    prog.impl_trait_in_trait_data = assoc.rpitit.into_iter().collect();
                    prog.associated_types_for_impl_traits = assoc.associated.into_iter().collect();
                    prog.opaque_to_rpitit = assoc.opaque.into_iter().collect();
                    prog.trait_item_def_id = assoc.trait_items.into_iter().collect();
                }
            }
            for (i, items) in assoc.traits { prog.traits[i] = items; }
            for (i, items) in assoc.impl_items { prog.impls[i].items = items; }
        }
        prog.legacy_const_args.extend(self.legacy);
        prog.errors = self.errors;
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        if let Some(pool) = &self.pool { pool.stop(); }
        for worker in std::mem::take(&mut self.pool_workers) { let _ = worker.join(); }
    }
}

impl Program {
    /// The name of the crate `file` belongs to ("" before the file is assigned to one).
    pub fn file_crate_name(&self, file: u32) -> String {
        match self.file_crate.get(file as usize).and_then(|&k| self.crates.get(k as usize)) {
            Some(c) => self.syms.str(c.name).to_string(),
            None => String::new(),
        }
    }

    pub fn new(sess: &std::sync::Arc<crate::Session>) -> Program {
        let mut p = Program {
            codedb: None,
            section_statics: std::sync::OnceLock::new(),
            collected_starts: Vec::new(),
            session: sess.clone(),
            sources: Default::default(),
            demand_plan: None,
            load_recipe: Vec::new(),
            crate_envs: Default::default(),
            module_probes: Vec::new(),
            mod_dirs: Default::default(),
            source_versions: Default::default(),
            edit_versions: Vec::new(),
            edit_current: Default::default(),
            edit_boot: Default::default(),
            check_files: None,
            parse_reuse: Default::default(),
            syms: Interner::default(),
            files: Vec::new(),
            std_from_shared: false,
            ptr_bytes: sess.options.check_target.web().map_or(8, |w| w.bytes()),
            std_simd: false,
            std_overflow_checks: false,
            part_interned: Default::default(),
            pending_macs: Vec::new(),
            global_asms: Vec::new(),
            file_paths: Vec::new(),
            file_crate: Vec::new(),
            crates: Vec::new(),
            defs: Default::default(),
            mods: Default::default(),
            variants: Default::default(),
            impls: Default::default(),
            traits: Default::default(),
            imports: Default::default(),
            block_mods: Default::default(),
            block_owner: Default::default(),
            item_defs: Default::default(),
            reload: std::sync::OnceLock::from(ReloadFiles::default()),
            body_added: Vec::new(),
            node_id_to_def_id: Default::default(),
            legacy_const_args: Default::default(),
            legacy_const_attrs: Default::default(),
            declaration_versions: Default::default(),
            import_versions: Default::default(),
            adding_to: None,
            edit_mods: Vec::new(),
            def_id_to_node_id: Default::default(),
            impl_trait_in_trait_data: Default::default(),
            associated_types_for_impl_traits: Default::default(),
            opaque_to_rpitit: Default::default(),
            opaque_types_defined_by: Default::default(),
            trait_item_def_id: Default::default(),
            repeat_expr_counts: Default::default(),
            collected_definitions: Default::default(),
            legacy_call_names: Default::default(),
            def_disambiguators: Default::default(),
            new_defs: Default::default(),
            anon_def_names: Default::default(),
            child_definitions: Default::default(),
            body_defs: Default::default(),
            has_lazy_files: false,
            legacy_names: Default::default(),
            collected_relink: None,
            collected_recollect: Vec::new(),
            prim_defs: Vec::new(),
            prelude_crate: None,
            prelude_ids: Default::default(),
            trait_scope: Default::default(),
            errors: Vec::new(),
            macros: Default::default(),
            glob_cache: crate::conc::MemoMap::with_bits(NAME_MEMO_BITS),
            glob_amb_cache: Default::default(),
            glob_prec_cache: Default::default(),
            displaced: Default::default(),
            own_crates: Vec::new(),
            verified_pre_defs: 0,
            file_pre_defs: Default::default(),
            rsim_ext_cache: Default::default(),
            sim_ambiguity: None,
            sim_own: Vec::new(),
            sim_diags: None,
            sim_macros: None,
            scope_cache: crate::conc::MemoMap::with_bits(NAME_MEMO_BITS),
            import_used: Default::default(),
            glob_used: Default::default(),
            extern_used: Default::default(),
            body_memos: Default::default(),
            uses_stretch: RECORD_IMPORT_USES.load(std::sync::atomic::Ordering::Relaxed).then(|| RECORD_STRETCH.load(std::sync::atomic::Ordering::Relaxed)),
            trait_bind_cache: Default::default(),
            prelexed: Default::default(),
            ahead: Default::default(),
            pool: None,
            pool_workers: Vec::new(),
            load_syms: Vec::new(),
            foreign_walks: Default::default(),
            pending: Default::default(),
            cur_ahead: 0,
            cur_image: false,
            file_blocks: Default::default(),
            front_ahead: Vec::new(),
            front_graph: None,
            front_restored: Vec::new(),
            front_dep_names: Vec::new(),
            front_probes: Vec::new(),
            front_files: Vec::new(),
            front_macro_fragments: crate::fxhash::HashSet::default(),
            record_front: false,
            front_sink: None,
            lines_loaded: 0,
            boot_files: usize::MAX,
            boot_check_extras: Default::default(),
            boot_check_extras_prefix: Default::default(),
            boot_crate_facts: Default::default(),
            exec_profile_files: Default::default(),
            imports_done: false,
            deferred_imports: Vec::new(),
            skipped_files: HashMap::default(),
            deferred_waits: HashMap::default(),
            deferred_binds: HashMap::default(),
            glob_import: HashMap::default(),
            imports_of_module: HashMap::default(),
            import_settle: false,
            import_failed: Default::default(),
            load_graph: None,
            cur_mod_path: String::new(),
            module_load_stack: Vec::new(),
        };
        for kw in INITIAL_NAMES {
            p.syms.intern(kw);
        }
        for (name, prim) in PRIMS {
            let s = p.syms.intern(name);
            debug_assert_eq!(s as usize, INITIAL_NAMES.len() + p.prim_defs.len());
            let d = p.add_def(Def { kind: DefKind::Prim(prim), name: s, parent: NO_DEF, file: 0, item: ItemId(0), sub: 0, is_pub: true, krate: 0, scope: 0 });
            p.prim_defs.push(d);
        }
        p
    }

    /// Primitive symbols follow the initial names in PRIMS order. Collected
    /// images retain that numbering, including for names shadowed in a module.
    #[inline]
    pub fn primitive(&self, name: Sym) -> Option<(DefId, Prim)> {
        let i = (name as usize).wrapping_sub(INITIAL_NAMES.len());
        let &(_, prim) = PRIMS.get(i)?;
        Some((self.prim_defs[i], prim))
    }

    /// Rebuild once when restoring a collected image; ordinary loading maintains these
    /// at insertion. These indexes are derived state, not part of the image format.
    fn reload_files(&self) -> &ReloadFiles {
        self.reload.get_or_init(|| {
            let mut r = ReloadFiles::default();
            for (i, d) in self.defs.iter().enumerate() { r.defs.entry(d.file).or_default().push(i as u32); }
            for (i, d) in self.mods.iter().enumerate() { r.mods.entry(d.file).or_default().push(i as u32); }
            r
        })
    }
    fn reload_files_mut(&mut self) -> &mut ReloadFiles {
        self.reload_files();
        self.reload.get_mut().unwrap()
    }
    /// Every def of the files of the visible crates (None: every crate's), from the per-file index.
    pub fn defs_in_visible_files(&self, visible: Option<&[bool]>) -> Vec<DefId> {
        (0..self.files.len() as u32)
            .filter(|&f| visible.map_or(true, |v| v.get(self.file_crate[f as usize] as usize).copied().unwrap_or(true)))
            .flat_map(|f| self.defs_in_file(f).iter().map(|&d| DefId(d))).collect()
    }
    pub fn defs_in_file(&self, file: u32) -> &[u32] {
        self.reload_files().defs.get(&file).map_or(&[], Vec::as_slice)
    }

    pub fn set_def_file(&mut self, def: DefId, file: u32) {
        let old = self.defs[def.0 as usize].file;
        if old == file { return; }
        let r = self.reload_files_mut();
        if let Some(ids) = r.defs.get_mut(&old) { ids.retain(|i| *i != def.0); }
        r.defs.entry(file).or_default().push(def.0);
        self.defs[def.0 as usize].file = file;
    }
    pub fn set_mod_file(&mut self, module: u32, file: u32) {
        let krate = self.mods[module as usize].krate as usize;
        if self.crates[krate].root_mod == module {
            self.crates[krate].recursion_limit = recursion_limit(&self.files[file as usize]);
        }
        let old = self.mods[module as usize].file;
        if old == file { return; }
        let r = self.reload_files_mut();
        if let Some(ids) = r.mods.get_mut(&old) { ids.retain(|i| *i != module); }
        r.mods.entry(file).or_default().push(module);
        self.mods[module as usize].file = file;
    }

    pub fn add_def(&mut self, d: Def) -> DefId {
        // an index not built yet finds the new definition when it is built
        if let Some(r) = self.reload.get_mut() { r.defs.entry(d.file).or_default().push(self.defs.len() as u32); }
        self.defs.push(d);
        DefId(self.defs.len() as u32 - 1)
    }

    /// The enclosing type-checking owner, through nested opaque definitions.
    pub fn opaque_owner(&self, mut d: DefId) -> DefId {
        while self.def(d).kind == DefKind::OpaqueTy { d = self.def(d).parent; }
        d
    }

    /// A definition: a skeleton one, or one of a lazily parsed body (opening the body on the
    /// first need: a body-local id decoded from a cache names a body nothing opened yet).
    #[inline(always)]
    pub fn def(&self, d: DefId) -> &Def {
        if d.is_body_local() { return self.def_body_local(d); }
        &self.defs[d.0 as usize]
    }

    #[cold]
    #[inline(never)]
    fn def_body_local(&self, d: DefId) -> &Def {
        &self.body_defs_of(d.body_owner()).defs[d.body_ord()]
    }

    /// The definitions of lazily parsed body owner `owner`, opening it if no one has yet.
    /// Panics when the body does not parse: a body-local id of it cannot exist then.
    #[cold]
    #[inline(never)]
    pub fn body_defs_of(&self, owner: DefId) -> &OwnerBodyDefs {
        match self.body_defs.get(owner) {
            Some(b) => b,
            None => crate::def_collector::ensure_body_defs(self, owner).unwrap_or_else(|e| panic!("body definitions of `{}`: {e}", self.def_path(owner))),
        }
    }

    /// Whether `d` is a definition of this program: a skeleton one, or one of an opened body.
    #[inline]
    pub fn has_def(&self, d: DefId) -> bool {
        if d.is_body_local() { return self.body_defs.get(d.body_owner()).is_some_and(|b| d.body_ord() < b.defs.len()); }
        (d.0 as usize) < self.defs.len()
    }

    #[inline]
    pub fn def_node(&self, d: DefId) -> Option<(u32, NodeId)> {
        if d.is_body_local() {
            let b = self.body_defs_of(d.body_owner());
            return b.nodes.get(d.body_ord()).map(|&n| (b.file, n));
        }
        self.def_id_to_node_id.get(&d).copied()
    }

    /// Collected skeleton definitions with an AST node, including its file version (the opened
    /// bodies' are `opened_body_defs`).
    pub fn def_nodes(&self) -> impl Iterator<Item = (DefId, (u32, NodeId))> + '_ {
        self.def_id_to_node_id.iter().map(|(&d, &node)| (d, node))
    }

    /// The definition of AST node `node` of `file`, found within `owner` (an item, or a
    /// definition inside one): a lazily parsed body's own nodes are the body's, opened here if
    /// no one has yet, also when an edit replaced `file` (body_defs_in). None for `owner`: a node
    /// outside every fn body (signatures, items).
    /// A lazy fn's signature nodes (`[u8; 16]`, a const argument) are the skeleton's: they are
    /// found without opening its body (the body opens only for a node neither holds).
    #[inline]
    pub fn node_def_in_owner(&self, owner: Option<DefId>, file: u32, node: NodeId) -> Option<DefId> {
        let root = owner.map(DefId::skeleton);
        if let Some(b) = root.and_then(|r| self.body_defs.get(r)).filter(|b| b.file == file) {
            if let Some(ord) = b.ord_of(node) { return Some(DefId::body_local(root.unwrap(), ord as u16)); }
        }
        if let Some(&d) = self.node_id_to_def_id.get(&(file, node)) { return Some(d); }
        if !self.has_lazy_files { return None; }
        let root = root?;
        if !matches!(node, NodeId::Closure(_) | NodeId::AnonConst(_) | NodeId::InlineConst(_) | NodeId::AsyncBody(_))
            || self.body_defs.get(root).is_some() { return None; }
        self.body_defs_in(root, file)?.ord_of(node).map(|ord| DefId::body_local(root, ord as u16))
    }

    /// The definitions of fn `owner`'s body in file version `file`, when that version parses it
    /// lazily, opening it if no one has yet. None: `file` holds no lazily parsed body of `owner`
    /// (an eagerly parsed version's definitions are the program's), or the body does not parse.
    pub fn body_defs_in(&self, owner: DefId, file: u32) -> Option<&OwnerBodyDefs> {
        if let Some(b) = self.body_defs.get(owner) { return (b.file == file).then_some(b); }
        self.lazy_body_item(owner, file)?;
        crate::def_collector::ensure_body_defs(self, owner).ok()
    }

    /// Fn `owner`'s item in file version `file`, when that version parses its body lazily: the
    /// owner's current version, or the one an edit replaced. Opens nothing.
    pub fn lazy_body_item(&self, owner: DefId, file: u32) -> Option<ItemId> {
        if !self.has_lazy_files || owner.is_body_local() || owner.0 > BODY_DEF_MAX_OWNER || !self.has_def(owner) { return None; }
        let def = &self.defs[owner.0 as usize];
        if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn) || self.files[file as usize].lazy.is_none() { return None; }
        let item = if def.file == file { def.item }
            else if self.first_version(def.file) == file { item_in_version(self, owner, file)? }
            else { return None };
        let ast = &self.files[file as usize].ast;
        matches!(ast.items.get(item.0 as usize).map(|i| &i.kind), Some(ItemKind::Fn(sig, body, _))
            if body.is_none() && ast.fn_sig(*sig).lazy_body.is_some()).then_some(item)
    }

    pub fn node_def_in_owner_ensure(&self, owner: DefId, file: u32, node: NodeId) -> Option<DefId> {
        self.node_def_in_owner(Some(owner), file, node)
    }

    #[inline]
    pub fn is_repeat_expr_count(&self, d: DefId) -> bool {
        if d.is_body_local() { return self.body_defs_of(d.body_owner()).repeat_counts.contains(&(d.body_ord() as u16)); }
        self.repeat_expr_counts.contains(&d)
    }

    /// Whether `d` is a fn whose current body's definitions are body-local (that body is lazily
    /// parsed): read from the skeleton alone, the same whether the body was opened or not. False
    /// once an edit gave it an eagerly parsed one, though its replaced body's definitions stay.
    #[inline]
    pub fn fn_is_lazy(&self, d: DefId) -> bool {
        self.has_lazy_files && !d.is_body_local() && self.defs.get(d.0 as usize).is_some_and(|def| self.lazy_body_item(d, def.file).is_some())
    }

    /// Whether fn item `(file, item)` has a body (written, or lazily parsed), without opening a
    /// lazily parsed one.
    #[inline]
    pub fn fn_has_body(&self, file: u32, item: ItemId) -> bool {
        let ast = &self.files[file as usize].ast;
        matches!(ast.items.get(item.0 as usize).map(|i| &i.kind),
            Some(ItemKind::Fn(sig, body, _)) if body.is_some() || ast.fn_sig(*sig).lazy_body.is_some())
    }

    /// Note file `file` (just added or replaced): a lazily parsed one makes `has_lazy_files`.
    #[inline]
    pub fn note_file(&mut self, file: usize) {
        self.has_lazy_files |= self.files.get(file).is_some_and(|f| f.lazy.is_some());
    }

    /// `has_lazy_files` from the files themselves (after a restore or a truncation).
    pub fn recount_lazy_files(&mut self) {
        self.has_lazy_files = self.files.iter().any(|f| f.lazy.is_some());
    }

    /// The anonymous constants (`AnonConst` nodes) of lazily parsed body owner `owner`, opening it.
    pub fn owner_body_anon_consts(&self, owner: DefId) -> Vec<(DefId, ExprId)> {
        if !self.fn_is_lazy(owner) { return Vec::new(); }
        let Ok(b) = crate::def_collector::ensure_body_defs(self, owner) else { return Vec::new() };
        b.nodes.iter().enumerate().filter_map(|(i, n)| match n {
            NodeId::AnonConst(e) => Some((DefId::body_local(owner, i as u16), *e)),
            _ => None,
        }).collect()
    }

    /// The definitions of the bodies opened so far (opening none).
    pub fn opened_body_defs(&self) -> impl Iterator<Item = (DefId, &Def)> + '_ {
        self.body_defs.owners().flat_map(|(owner, b)| b.defs.iter().enumerate().map(move |(i, d)| (DefId::body_local(owner, i as u16), d)))
    }

    /// The node of an opened body's definition (None: not body-local, or its body is not open).
    pub fn opened_def_node(&self, d: DefId) -> Option<(u32, NodeId)> {
        if !d.is_body_local() { return None; }
        let b = self.body_defs.get(d.body_owner())?;
        b.nodes.get(d.body_ord()).map(|&n| (b.file, n))
    }

    pub(crate) fn forget_legacy_names(&mut self) {
        *self.legacy_names.get_mut().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// legacy_callee_names of the current legacy_const_attrs, made once per attribute table.
    pub(crate) fn legacy_callee_names(&self) -> std::sync::Arc<crate::fxhash::HashSet<Sym>> {
        // (the entry holds its table: no later table can take its address)
        let mut g = self.legacy_names.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((k, names)) = g.as_ref() { if std::sync::Arc::ptr_eq(k, &self.legacy_const_attrs) { return names.clone(); } }
        let names = std::sync::Arc::new(crate::def_collector::legacy_callee_names(self, &self.legacy_const_attrs));
        *g = Some((self.legacy_const_attrs.clone(), names.clone()));
        names
    }

    /// Find an async body by block when its owning item is unavailable.
    pub fn async_body_def_by_block(&self, file: u32, block_id: u32) -> Option<DefId> {
        let is_block = |item| self.fn_body(file, item).expect("async body").is_some_and(|b| b.0 == block_id);
        self.node_id_to_def_id.iter().find_map(|(&(f, node), &def)| {
            let NodeId::AsyncBody(item) = node else { return None };
            (f == file && is_block(item)).then_some(def)
        }).or_else(|| {
            // (an opened lazily parsed `async fn` body's: body-local)
            self.body_defs.owners().filter(|(_, b)| b.file == file).find_map(|(owner, b)| b.nodes.iter().enumerate().find_map(|(k, &node)| {
                let NodeId::AsyncBody(item) = node else { return None };
                is_block(item).then(|| DefId::body_local(owner, k as u16))
            }))
        })
    }

    pub fn name(&self, d: DefId) -> &str {
        self.syms.str(self.def(d).name)
    }

    /// File `file`'s body blocks that hold items (directly or in a block below them), as its
    /// parse indexed them: what gives a block its anonymous module.
    pub fn body_blocks(&self, file: u32) -> Option<&BodyBlocks> {
        self.file_blocks.get(file as usize)
    }

    pub fn src(&self, file: u32) -> Src<'_> {
        self.files[file as usize].src_view()
    }

    /// Cached per-file profile handle; no path lookup or global lock after its
    /// first use. File IDs are append-only, including deferred loads and edits.
    pub fn exec_profile_file(&self, file: u32) -> Option<std::sync::Arc<crate::exec_profile::File>> {
        if !self.session.runtime.profile { return None; }
        let files = self.exec_profile_files.get_or_init(Default::default);
        if let Some(f) = files.get(&file) { return Some(f); }
        let f = crate::exec_profile::file(self.file_paths.get(file as usize)?);
        f.note(crate::exec_profile::LOADED);
        files.insert(file, f.clone());
        Some(f)
    }

    /// A fn item's body block: the one in its file's tree, or its deferred body.
    /// Rust demand mode materializes only the queried item. Err: that body's parse error.
    pub fn fn_body(&self, file: u32, item: ItemId) -> Result<Option<BlockId>, String> {
        if let Some(f) = self.exec_profile_file(file) { f.note(crate::exec_profile::BODY); }
        let pf = &self.files[file as usize];
        match &pf.ast.item(item).kind {
            ItemKind::Fn(_, b, _) if b.is_some() => {
                if item.0 as usize >= pf.ast.items.len() {
                    self.intern_opened_part_idents(file);
                }
                Ok(b.get())
            }
            ItemKind::Fn(..) => match pf.lazy_body(item, &self.crates[self.file_crate[file as usize] as usize].cfg) {
                Some(r) => {
                    self.intern_opened_part_idents(file);
                    r.map(|x| Some(x.0))
                }
                None => Ok(None),
            },
            _ => Ok(None),
        }
    }

    /// Return a const/static initializer in its declaration's context.
    pub fn const_body(&self, file: u32, item: ItemId) -> Result<Option<ExprId>, String> {
        if let Some(f) = self.exec_profile_file(file) { f.note(crate::exec_profile::BODY); }
        let pf = &self.files[file as usize];
        Ok(match pf.ast.item(item).kind {
            ItemKind::Const(_, e) | ItemKind::Static(_, _, e) => e.get(),
            _ => None,
        })
    }

    /// The expression/pattern ranges of an item and its demanded body.
    pub fn body_ranges(&self, file: u32, item: ItemId) -> Result<([u32; 4], Option<[u32; 4]>), String> {
        if let Some(f) = self.exec_profile_file(file) { f.note(crate::exec_profile::BODY); }
        let pf = &self.files[file as usize];
        let r = pf.ast.item(item).ranges;
        let lazy = pf.lazy_body(item, &self.crates[self.file_crate[file as usize] as usize].cfg).transpose()?.map(|b| b.1);
        if lazy.is_some() || item.0 as usize >= pf.ast.items.len() {
            self.intern_opened_part_idents(file);
        }
        Ok((r, lazy))
    }

    /// Interns identifiers from any already-opened `FilePart` of `file` without triggering
    /// lazy part parsing.
    fn intern_opened_part_idents(&self, file: u32) {
        let pf = &self.files[file as usize];
        if pf.part.get().is_none() {
            return;
        }
        // per program: a std file's part is shared with the proc-macro world (SharedParse),
        // each program interns its identifiers in its own table
        for part in pf.parts() {
            if part.toks.is_empty() { continue; }
            let mut interned = self.part_interned.lock().unwrap_or_else(|e| e.into_inner());
            if !interned.insert((file, part.tok_base)) { continue; }
            for t in part.toks.iter() {
                let t = &t;
                if matches!(t.kind, crate::lexer::T::Ident | crate::lexer::T::RawIdent | crate::lexer::T::Lifetime) {
                    let b = pf.bytes(t.lo, t.hi);
                    let b = if t.kind == crate::lexer::T::Lifetime { &b[1.min(b.len())..] } else { b.strip_prefix(b"r#").unwrap_or(b) };
                    if let Ok(s) = std::str::from_utf8(b) { self.syms.intern_late(s); }
                }
            }
        }
    }

    /// Interns the identifiers of a file's lazily parsed bodies' expansions (the file's own
    /// tokens were interned at load), once, after parsing them.
    pub fn part_idents(&self, file: u32) {
        let pf = &self.files[file as usize];
        if pf.lazy.is_none() {
            return;
        }
        if pf.part(&self.crates[self.file_crate[file as usize] as usize].cfg).is_none() { return; }
        self.intern_opened_part_idents(file);
    }

    /// The expression id ranges of an item, its lazily parsed body's included (parsing it).
    pub fn item_expr_ranges(&self, file: u32, item: ItemId) -> Vec<(u32, u32)> {
        match self.body_ranges(file, item) {
            Ok((r, r2)) => {
                let mut v = vec![(r[0], r[1])];
                if let Some(r2) = r2 {
                    v.push((r2[0], r2[1]));
                }
                v
            }
            Err(_) => {
                let r = self.files[file as usize].ast.item(item).ranges;
                vec![(r[0], r[1])]
            }
        }
    }

    pub fn legacy_const_call(&self, mut owner: DefId, file: u32, expr: ExprId) -> Option<&crate::def_collector::LegacyConstArgs> {
        // a lazily parsed body's calls are its own (ensure_body_defs), before its signature's
        if self.has_lazy_files {
            if let Some(call) = self.body_defs_in(owner.skeleton(), file).and_then(|b| b.legacy.as_deref()?.calls.get(&expr)) { return Some(call); }
        }
        while owner != NO_DEF {
            if let Some(result) = self.legacy_const_args.get(&owner) {
                return if result.file == file { result.calls.get(&expr) } else { None };
            }
            owner = self.def(owner).parent;
        }
        None
    }

    /// Whether the path at `pos` of `file`, in `owner` or an item around it, names a generic
    /// parameter where a constant may not (LegacyOwner::restricted): collection reported it, and
    /// rustc resolves the path to an error, which reports nothing more. (Every such path has its
    /// error in `errors`: a program without errors answers at once.)
    pub fn const_param_restricted(&self, mut owner: DefId, file: u32, pos: u32) -> bool {
        if self.has_lazy_files {
            let root = owner.skeleton();
            if let Some(result) = self.body_defs_in(root, file).and_then(|b| b.legacy.as_deref()).filter(|r| !r.restricted.is_empty()) {
                let Some(item) = self.lazy_body_item(root, file) else { return false };
                let lo = self.files[file as usize].ast.item(item).lo;
                if pos >= lo && result.restricted.contains(&(pos - lo)) { return true; }
            }
        }
        if self.errors.is_empty() { return false; }
        while owner != NO_DEF {
            if let Some(result) = self.legacy_const_args.get(&owner).filter(|r| r.file == file && !r.restricted.is_empty()) {
                let lo = self.files[file as usize].ast.item(self.def(owner).item).lo;
                if pos >= lo && result.restricted.contains(&(pos - lo)) { return true; }
            }
            owner = self.def(owner).parent;
        }
        false
    }

    pub fn ident(&mut self, file: u32, id: Ident) -> Sym {
        let f = &self.files[file as usize];
        let bytes = f.bytes(id.lo, id.hi);
        self.syms.intern_bytes(bytes.strip_prefix(b"r#").unwrap_or(bytes))
    }

    /// The symbol of item `item`'s name `id`.
    fn item_name(&mut self, file: u32, item: ItemId, id: Ident) -> Sym {
        match self.file_pre_defs.get(&file).and_then(|pre| pre.name(item)) {
            Some(name) => name,
            None => self.ident(file, id),
        }
    }

    pub fn why_def(&self, def: DefId, kind: &str) -> crate::why::Cause {
        let d = self.def(def);
        let pos = self.files[d.file as usize].ast.item(d.item).lo;
        let loc = self.source_location(d.file, pos);
        crate::why::Cause::new(loc.source.path(), loc.source.line_col(loc.span.lo).0, kind, &format!("{} [def:{}]", self.def_path(def), def.0))
    }

    pub fn why_expr(&self, file: u32, pos: u32, def: DefId, kind: &str) -> crate::why::Cause {
        let loc = self.source_location(file, pos);
        crate::why::Cause::new(loc.source.path(), loc.source.line_col(loc.span.lo).0, kind, &self.def_path(def))
    }

    /// Readable path of a def, for messages.
    pub fn def_path(&self, d: DefId) -> String {
        // the names borrowed outermost-last, then one String (a name per slot: every new slot)
        let mut parts: [&str; 64] = [""; 64];
        let mut n = 0;
        let mut len = 0;
        let mut cur = d;
        while cur != NO_DEF && n < 64 {
            let def = self.def(cur);
            parts[n] = self.syms.str(def.name);
            len += parts[n].len() + 2;
            n += 1;
            cur = def.parent;
        }
        let mut out = String::with_capacity(len);
        for (i, p) in parts[..n].iter().rev().enumerate() {
            if i > 0 { out.push_str("::"); }
            out.push_str(p);
        }
        out
    }

    /// Current module versions, one per authored path `keep` takes (excluding deferred macro
    /// fragments).
    pub fn current_source_files(&self, keep: impl Fn(&str) -> bool) -> std::collections::BTreeMap<String, u32> {
        self.current_source_file_sets(keep).into_iter().filter_map(|(path, files)| Some((path, *files.last()?))).collect()
    }

    /// `current_source_files` with every version of a path: one per crate and module. A `--lib`
    /// test root's harness crate and the plain library its dev-dependencies link are two crates
    /// of one path (M50); one file declared as two modules (`#[path]` on both) is two versions,
    /// each parsed as its module (relax issue 135). In module order; the last is the one
    /// `current_source_files` names. `keep` picks the paths before any is copied: a live session
    /// asking whether its few saved paths are sources had every module's path (std's too) cloned
    /// into the map, 25-40 ms of the owner per edit (an app, 11-04).
    pub fn current_source_file_sets(&self, keep: impl Fn(&str) -> bool) -> std::collections::BTreeMap<String, Vec<u32>> {
        let mut files: std::collections::BTreeMap<String, Vec<u32>> = std::collections::BTreeMap::new();
        self.live_module_files(keep, |path, file| {
            // the last module of a path orders its file last (an inline module is its file's:
            // one entry)
            let of = files.entry(path.clone()).or_default();
            of.retain(|&f| f != file);
            of.push(file);
        });
        files
    }

    /// `current_source_file_sets` in the crate `current_source_files` names: each module's
    /// version of a path there (the check server's files).
    pub fn current_source_module_files(&self, keep: impl Fn(&str) -> bool) -> std::collections::BTreeMap<String, Vec<u32>> {
        let mut files = self.current_source_file_sets(keep);
        for of in files.values_mut() {
            let krate = of.last().and_then(|&f| self.file_crate.get(f as usize)).copied();
            of.retain(|&f| self.file_crate.get(f as usize).copied() == krate);
        }
        files
    }

    /// Each live module's path and file, in module order, for the paths `keep` takes.
    fn live_module_files(&self, keep: impl Fn(&str) -> bool, mut each: impl FnMut(&String, u32)) {
        let mut bound = Vec::with_capacity(self.mods.len());
        for module in &self.mods {
            // Refused module additions keep their definitions for old compiler
            // references, but their files are not versions of the running tree.
            let live = module.parent_mod.is_none_or(|parent| {
                bound[parent as usize] && (module.lexical_parent.is_some()
                    || self.mods[parent as usize].types.get(&self.def(module.def).name) == Some(&module.def))
            });
            bound.push(live);
            // A deferred expansion can declare a block module. Its file has the
            // invocation's path but only a fragment of the authored source.
            if !live || self.front_macro_fragments.contains(&(module.file as usize)) { continue; }
            if let Some(path) = self.file_paths.get(module.file as usize).filter(|p| keep(p)) {
                each(path, module.file);
            }
        }
    }

    // ------------------------------------------------------------ loading

    /// Loads a crate from its root file: parses every active module file.
    pub fn load_crate(&mut self, name: &str, root: &str, edition: u16, cfg: CfgSet, deps: Vec<(Sym, u32)>) -> Result<u32, String> {
        // Standalone callers may consume declarations without resolving imports later.
        let first = self.defs.len();
        let krate = self.load_crate_deferred(name, root, edition, cfg, deps)?;
        crate::def_collector::flush_new_defs(self);
        let mut own = vec![false; self.crates.len()];
        own[krate as usize] = true;
        crate::assoc::collect_loaded(self, first, &own);
        Ok(krate)
    }

    /// A batch loader finishes associated declarations once, after resolving imports. A crate that
    /// fails leaves those before it whole.
    pub fn load_crate_deferred(&mut self, name: &str, root: &str, edition: u16, cfg: CfgSet, deps: Vec<(Sym, u32)>) -> Result<u32, String> {
        let r = self.load_crate_files(name, root, edition, cfg, deps);
        // files no module loads (cfg'd out in ways the scan does not see)
        let unused = std::mem::take(&mut self.pending);
        if let Some(pool) = &self.pool { pool.cancel(self.cur_ahead, &unused.into_iter().map(|(_, p)| p).collect::<Vec<_>>()); }
        self.prelexed.clear();
        if self.ahead.is_empty() { self.end_preload(); }
        // The image contract covers this boot load only. Later generated files and live
        // module loads must not inherit the last boot crate's no-parse assertion.
        self.cur_image = false;
        if self.verified_pre_defs != 0 {
            eprintln!("relax pre-defs: {name}: verified {} owners", std::mem::take(&mut self.verified_pre_defs));
        }
        self.file_pre_defs.clear();
        // (a batch adds its definitions to the tables once, after its last crate)
        if self.ahead.is_empty() || r.is_err() { crate::def_collector::flush_new_defs(self); }
        let krate = r?;
        std::sync::Arc::make_mut(&mut self.macros).seal_crate(name);
        if let Some(pool) = &self.pool { pool.crate_loaded(self.cur_ahead, self.macros.clone()); }
        Ok(krate)
    }

    /// Every preloaded crate is in: no worker thread outlives the load (a later fork).
    fn end_preload(&mut self) {
        if let Some(pool) = self.pool.take() { pool.finish(); }
        self.load_syms = Vec::new();
        self.foreign_walks = Default::default();
        for h in std::mem::take(&mut self.pool_workers) {
            let _ = h.join();
        }
        // (a plan still planning is not waited for: it indexes files, or it would be done)
        if self.demand_plan.as_ref().and_then(|p| p.ready()).is_some_and(|p| p.counts().1 == 0) { self.demand_plan = None; }
    }

    /// load_crate_deferred's crate and its files, without the end of its load.
    fn load_crate_files(&mut self, name: &str, root: &str, edition: u16, cfg: CfgSet, deps: Vec<(Sym, u32)>) -> Result<u32, String> {
        self.mark_collected_start();
        let _mem = crate::memstat::tag(crate::memstat::Tag::ProgramItems);
        let krate = self.crates.len() as u32;
        if name == "core" {
            // S2 fmt ABI (std core has core::fmt::rt): format macros expand to it (fmtmac.rs);
            // every loader (driver, bring-up checker) goes through here
            let dir = std::path::Path::new(root).parent().map(|p| p.to_path_buf()).unwrap_or_default();
            std::sync::Arc::make_mut(&mut self.macros).s2_fmt = crate::vfs::exists(dir.join("fmt/mod.rs"));
        }
        let cname = self.syms.intern(name);
        let root_def = self.add_def(Def { kind: DefKind::Mod, name: cname, parent: NO_DEF, file: 0, item: ItemId(0), sub: 0, is_pub: true, krate, scope: 0 });
        let root_mod = self.new_module(root_def, None, None, krate, 0);
        self.defs[root_def.0 as usize].sub = root_mod;
        self.defs[root_def.0 as usize].scope = root_mod;
        self.crates.push(CrateInfo { name: cname, root_mod, edition, recursion_limit: 128, deps, cfg, proc_macro: false, is_bin: false, harness: false, validate: false, rustc_laid: false, relaxed: Default::default(), export_opt_level: Default::default(), features: Default::default(), impl_view: Default::default(), root_path: root.to_string(), context: crate::source_context::Context::new(root, self.sources.clone(), &self.session), env: None });
        let kname = self.syms.str(cname).to_string();
        let akey = crate::preload::crate_key(&kname, root, &self.crates[krate as usize].cfg);
        if !self.ahead.contains_key(&akey) {
            if crate::preload::trace() {
                eprintln!("boot-trace: {} ({}) was not preloaded", kname, root);
            }
            // A single-crate caller has not supplied its future consumers or
            // runtime entry names. Keep that boundary eager; a complete preload
            // graph (the run/makepad drivers) can safely close demand first.
            self.start_preload(vec![crate::preload::PreCrate {
                is_bin: false, harness: false,
                name: kname.clone(),
                root: root.to_string(),
                edition,
                cfg: self.crates[krate as usize].cfg.clone(),
                deps: Vec::new(),
                proc_macro: false,
                image_deps: Vec::new(),
                image_dep_names: Vec::new(),
            }], None, false, true);
        }
        let ci = self.ahead.remove(&akey).unwrap();
        self.cur_ahead = ci;
        let _reads = self.pool.as_ref().unwrap().bind_reads();
        self.crates[krate as usize].context = self.pool.as_ref().unwrap().context(ci);
        self.crates[krate as usize].env = self.pool.as_ref().unwrap().crate_env(ci as usize);
        let ahead = self.pool.as_ref().unwrap().try_take_ahead(ci)?;
        self.module_probes.extend(ahead.probes.iter().cloned());
        if self.record_front {
            // A restored crate already owns its disk metadata; do not re-encode its macro
            // definitions into a second heap buffer during a warm boot.
            self.front_ahead.push(if ahead.image { Vec::new() } else { crate::crate_image::encode(&ahead) });
            self.front_restored.push(ahead.image || ahead.valid);
            self.front_dep_names.push(self.pool.as_ref().map(|p| p.dep_names(ci)).unwrap_or_default());
            self.front_probes.push(Vec::new());
        }
        self.cur_image = ahead.image;
        if self.pool_workers.is_empty() && !ahead.image {
            // no parse workers: the loader parses from the scan's tokens
        } else {
            self.pending.extend(ahead.files.iter().map(|p| (ci, p.clone())));
        }
        // the crate's macro_rules! before its files parse: rustc makes `#[macro_export]` macros
        // available at `crate::name` regardless of textual order, and a file can use macros of
        // modules declared before it (the preload's scan found them)
        {
            let _profile = crate::load_profile::span(self.session.runtime.profile, "crate-macro-publication", &ahead.name);
            // the extern prelude is the crate's dependencies as this load names them (every
            // loader passes them here; a preload without them -- the bring-up checker's, the
            // proc-macro host's -- gets them now): macro paths through `dep::` resolve with it
            let externs: Vec<_> = self.crates[krate as usize].deps.iter().filter_map(|(s, ci)| {
                self.crates.get(*ci as usize).map(|c| (self.syms.str(*s).to_string(), self.syms.str(c.name).to_string()))
            }).collect();
            let resolved = self.pool.as_ref().and_then(|p| p.take_scope(ci, &externs));
            crate::preload::publish_macros(std::sync::Arc::make_mut(&mut self.macros), &ahead.name,
                &ahead.defs, &ahead.aliases, &ahead.mods, &ahead.macro_use, &externs, resolved);
        }
        if let Some(pool) = &self.pool { pool.start_parsing(ci, self.macros.clone()); }
        let pre_derives = if !ahead.prelexed.is_empty() {
            // This raw-source optimization has no token-origin context. Lowered files
            // expand derives inside their normal token-input parse instead.
            let files: Vec<(&str, &[u8], &[crate::lexer::Tok])> = ahead.prelexed.iter().map(|(p, s, t, _)| (p.as_str(), &s[..], &t[..])).collect();
            Some(crate::builtins::pre_expand_derives(&kname, self.crates[krate as usize].env.as_ref(), &files, &self.crates[krate as usize].cfg, edition))
        } else { None };
        for (p, s, t, m) in ahead.prelexed {
            self.prelexed.insert(p, (s, t, m));
        }
        self.cur_mod_path = kname.clone();
        let file = self.load_file(root, edition, krate)?;
        self.set_def_file(root_def, file);
        self.set_mod_file(root_mod, file);
        let dir = dir_of(root).to_string();
        let items = self.files[file as usize].ast.root_items.clone();
        let r = self.collect_items(file, &items, root_mod, &dir, true);
        // the injected `extern crate std;` (`extern crate core;` under #![no_std]): in edition
        // 2015 the crate root binds it, so `::core::..` / `super::core` / `use std::..` resolve
        // (from 2018 on it is not nameable as `crate::std`)
        if edition == 2015 {
            let f = &self.files[file as usize];
            let no_std = f.ast.root_attrs.iter().any(|a| a.inner && a.toks.hi > a.toks.lo && f.tok_text(a.toks.lo) == "no_std");
            let inj = self.syms.intern(if no_std { "core" } else { "std" });
            let bound = self.mods[root_mod as usize].types.contains_key(&inj) || self.imports.iter().any(|i| i.module == root_mod && i.bind == Some(inj));
            if bound && self.crates[krate as usize].deps.iter().any(|x| x.0 == inj) { self.report_injected_clash(root_mod, inj); }
            if !bound && self.crates[krate as usize].deps.iter().any(|x| x.0 == inj) {
                self.imports.push(Import { module: root_mod, global: true, segs: vec![(SegKind::Ident, inj)], bind: Some(inj), glob: false, is_pub: false, done: false, file, pos: 0, ext: true, bound: BOUND_INJECTED });
            }
        }
        r?;
        self.expand_pending(krate, edition);
        drop(pre_derives);
        Ok(krate)
    }

    #[cfg(test)]
    pub(crate) fn preload_pool(&self) -> &crate::preload::Pool { self.pool.as_ref().expect("a preload") }

    /// Scan and lower `crates` ahead of load_crate. Each crate's parse workers start
    /// when its dependency macro environment is ready (preload.rs).
    pub fn preload(&mut self, crates: Vec<crate::preload::PreCrate>) {
        self.preload_images(crates, None);
    }

    pub fn preload_images(&mut self, crates: Vec<crate::preload::PreCrate>, images: Option<&dyn crate::crate_image::CrateImages>) {
        self.preload_images_bounded(crates, images, false, None);
    }

    /// Limit queued heap parses to the loading crate and its successor when the driver
    /// retires completed crates to disk. Other loaders retain the original scheduling.
    /// A collected suffix may supply the completed plan for its entire graph.
    pub fn preload_images_bounded(&mut self, crates: Vec<crate::preload::PreCrate>, images: Option<&dyn crate::crate_image::CrateImages>, bounded: bool, plan: Option<std::sync::Arc<crate::preload::DemandPlan>>) {
        self.start_preload_plan(crates, images, bounded, false, plan, None, None);
    }

    /// preload_images for a caller that has not named the crates' consumers (the proc-macro world's
    /// std): every file of each crate, no demand selection, as a crate that was not preloaded.
    pub fn preload_images_eager(&mut self, crates: Vec<crate::preload::PreCrate>, images: Option<&dyn crate::crate_image::CrateImages>) {
        self.start_preload(crates, images, false, true);
    }

    fn start_preload(&mut self, crates: Vec<crate::preload::PreCrate>, images: Option<&dyn crate::crate_image::CrateImages>, bounded: bool, eager_fallback: bool) {
        self.start_preload_plan(crates, images, bounded, eager_fallback, None, None, None);
    }

    pub fn preload_images_streaming(&mut self, crates: Vec<crate::preload::PreCrate>, pending_cfg: Vec<bool>, images: Option<&dyn crate::crate_image::CrateImages>, bounded: bool) -> std::sync::Arc<crate::preload::Pool> {
        self.start_preload_plan(crates, images, bounded, false, None, Some(pending_cfg), None);
        self.pool.as_ref().unwrap().clone()
    }

    /// Replay one prepared incarnation with the environment and selection it
    /// was parsed under. An earlier crate of the same key keeps its bindings.
    pub fn preload_namesake_image(&mut self, recipe: crate::preload::PreCrate, env: std::sync::Arc<crate::crates::CrateEnv>,
        image: &dyn crate::crate_image::CrateImages, plan: Option<std::sync::Arc<crate::preload::DemandPlan>>) {
        self.start_preload_plan(vec![recipe], Some(image), false, plan.is_none(), plan, None, Some(env));
    }

    /// Gives the crate of preload key `key` (preload::crate_key) its graph node environment: the
    /// preloads after this hand it to the crate's parses (FileCtx::env), and a crate of that key
    /// already loaded or restored takes it now.
    pub fn set_crate_env(&mut self, key: crate::preload::CrateKey, env: std::sync::Arc<crate::crates::CrateEnv>) {
        for c in &mut self.crates {
            if self.syms.str(c.name) == key.0 && c.root_path == key.1 && c.cfg.holds("test") == key.2 { c.env = Some(env.clone()); }
        }
        self.crate_envs.insert(key, env);
    }

    /// Gives this program `from`'s graph node environments (set_crate_env), those a streaming
    /// preload gave its crates too: a program built again from `from`'s crates (a replay, a
    /// restored collected image, which holds none) keeps each crate's node, and with it every
    /// definition's stable identity (stable::crate_ident: TypeId, cache keys). When both
    /// programs have matching crate indices, copy index-for-index so distinct nodes sharing a
    /// preload key keep their individual environments.
    pub fn inherit_crate_envs(&mut self, from: &Program) {
        let same_indices = self.crates.len() == from.crates.len()
            && self.crates.iter().zip(&from.crates).all(|(a, b)| {
                self.syms.str(a.name) == from.syms.str(b.name)
                    && a.root_path == b.root_path
                    && a.cfg.holds("test") == b.cfg.holds("test")
            });
        if same_indices {
            for (c, live) in self.crates.iter_mut().zip(&from.crates) {
                c.env.clone_from(&live.env);
            }
            self.crate_envs.clone_from(&from.crate_envs);
            return;
        }
        for (key, env) in &from.crate_envs {
            self.set_crate_env(key.clone(), env.clone());
        }
        for c in &from.crates {
            if let Some(env) = &c.env { self.set_crate_env(crate::preload::crate_key(from.syms.str(c.name), &c.root_path, &c.cfg), env.clone()); }
        }
    }

    /// The graph node environments set_crate_env gave `crates`, index for index (empty: none).
    fn preload_envs(&self, crates: &[crate::preload::PreCrate]) -> crate::preload::CrateEnvs {
        if self.crate_envs.is_empty() { return Vec::new(); }
        crates.iter().map(|c| self.crate_envs.get(&c.key()).cloned()).collect()
    }

    /// A script may explicitly emit cfg(test), which is part of the loader's crate key.
    pub fn update_preload_key(&mut self, slot: u32, old: crate::preload::CrateKey, new: crate::preload::CrateKey) {
        if old != new { self.ahead.remove(&old); self.ahead.insert(new, slot); }
    }

    pub fn finalize_streaming_recipe(&mut self, crates: Vec<crate::preload::PreCrate>) {
        self.front_graph = (self.record_front && self.sources.overridden_paths().is_empty())
            .then(|| crate::crate_image::GraphRecipe::new(&crates));
        self.load_recipe = crates;
    }

    fn start_preload_plan(&mut self, crates: Vec<crate::preload::PreCrate>, images: Option<&dyn crate::crate_image::CrateImages>, bounded: bool, eager_fallback: bool, plan: Option<std::sync::Arc<crate::preload::DemandPlan>>, pending: Option<Vec<bool>>, instance: Option<std::sync::Arc<crate::crates::CrateEnv>>) {
        let plan = plan.or_else(|| (pending.is_none() && !eager_fallback && !self.session.options.source_eager && self.sources.overridden_paths().is_empty())
            .then(|| images.and_then(|i| i.take_demand_plan(&crates))).flatten());
        if let Some(plan) = &plan {
            // Failed collected restoration still owns the plan's source IDs.
            // Its AST/reuse cells and subsequent collection share that registry.
            if let Some(context) = plan.contexts().first() { self.sources = context.sources().clone(); }
        }
        self.front_graph = (pending.is_none() && self.record_front && self.crates.is_empty() && self.sources.overridden_paths().is_empty())
            .then(|| crate::crate_image::GraphRecipe::new(&crates));
        let mut session = crate::Session { options: self.session.options.clone(), runtime: self.session.runtime.clone() };
        session.options.source_eager |= eager_fallback;
        let sess = &std::sync::Arc::new(session);
        // A file with a glob import and a derive asks whether `derive` is a proc macro. A crate that
        // loads later may import another name as `derive`, and a file that took the name for no
        // rename before then is parsed again (MacroUse::asks_hold). Counted as a rename from the start, each
        // question is recorded with its module instead, and the loader asks that one again.
        if !self.macros.renames.contains("derive") {
            let table = std::sync::Arc::make_mut(&mut *self.macros);
            std::sync::Arc::make_mut(&mut table.renames).insert("derive".to_string());
        }
        // Retire the old pool even when a failed load left crates waiting to start.
        if let Some(pool) = &self.pool { pool.stop(); }
        self.pool = None;
        for h in std::mem::take(&mut self.pool_workers) {
            let _ = h.join();
        }
        self.ahead = crates.iter().enumerate().map(|(i, c)| (c.key(), i as u32)).collect();
        let envs = if let Some(env) = instance {
            // A one-shot slot is independent of the graph's keyed recipe.
            vec![Some(env)]
        } else {
            if let Some(plan) = &plan {
                // A suffix retains the full recipe and dependency indices used by
                // the plan that certified its collected prefix.
                self.load_recipe = plan.crates().to_vec();
            } else if pending.is_none() { for c in &crates {
                if let Some(saved) = self.load_recipe.iter_mut().find(|old| old.name == c.name && old.root == c.root && old.cfg.holds("test") == c.cfg.holds("test")) { *saved = c.clone(); }
                else { self.load_recipe.push(c.clone()); }
            } }
            self.preload_envs(&crates)
        };
        let (pool, workers) = match pending {
            Some(pending) => crate::preload::start_preload_streaming(sess, crates, envs, &self.macros, images, bounded, self.sources.clone(), pending),
            None => crate::preload::start_with_plan(sess, crates, envs, &self.macros, images, bounded, self.sources.clone(), plan),
        };
        if let Some(sink) = &self.front_sink { pool.set_sink(sink.clone()); }
        self.demand_plan = pool.demand_plan.clone();
        self.pool = Some(pool);
        self.load_syms.clear();
        self.pool_workers = workers;
    }

    /// Rebuild at canonical module positions before exposing the replacement to
    /// immutable resolver/type-checker readers. Used for verification and edits
    /// that change the set of reached files.
    pub fn replay_sources(&self, sources: std::sync::Arc<crate::source::SourceRegistry>, eager: bool, contexts: Option<Vec<std::sync::Arc<crate::source_context::Context>>>) -> Result<Program, String> {
        self.replay_watched_sources(sources, eager, contexts, &mut Vec::new())
    }

    /// Keep negative module probes even when collection fails: a warm editor
    /// must notice a missing module appearing after an unsuccessful edit.
    pub fn replay_watched_sources(&self, sources: std::sync::Arc<crate::source::SourceRegistry>, eager: bool, contexts: Option<Vec<std::sync::Arc<crate::source_context::Context>>>, probes: &mut Vec<(String, bool)>) -> Result<Program, String> {
        let mut session = crate::Session { options: self.session.options.clone(), runtime: self.session.runtime.clone() };
        // Eagerness belongs to this replay. Preserve the configured rs_lazy so
        // a later edit can build a lazy plan after an eager editor query.
        session.options.source_eager = eager;
        session.runtime.lazy_verify = false;
        let session = std::sync::Arc::new(session);
        let mut recipe = self.load_recipe.clone();
        for c in &mut recipe { c.cfg.session = session.clone(); }
        let mut next = Program::new(&session);
        next.sources = sources;
        next.load_recipe = recipe.clone();
        next.ahead = recipe.iter().enumerate().map(|(i, c)| (c.key(), i as u32)).collect();
        next.inherit_crate_envs(self);
        let envs = next.preload_envs(&recipe);
        let (pool, workers) = crate::preload::start_with_contexts(&session, recipe, envs, &next.macros, None, false, next.sources.clone(), contexts);
        next.demand_plan = pool.demand_plan.clone();
        next.pool = Some(pool);
        next.pool_workers = workers;
        for c in &self.crates {
            let deps = c.deps.iter().map(|(name, index)| (next.syms.intern(self.syms.str(*name)), *index)).collect();
            let mut cfg = c.cfg.clone(); cfg.session = session.clone();
            let k = match next.load_crate(self.syms.str(c.name), c.root_path(), c.edition, cfg, deps) {
                Ok(k) => k,
                Err(error) => {
                    probes.extend(next.module_probes.iter().cloned());
                    if let Some(plan) = &next.demand_plan { probes.extend(plan.probes.iter().cloned()); }
                    return Err(error);
                }
            };
            next.crates[k as usize].proc_macro = c.proc_macro;
            next.crates[k as usize].is_bin = c.is_bin;
            next.crates[k as usize].harness = c.harness;
        }
        next.prelude_crate = self.prelude_crate;
        next.resolve_imports();
        probes.extend(next.module_probes.iter().cloned());
        Ok(next)
    }

    /// Compare the complete lazy replay with a separately parsed eager program.
    /// Reached files reuse their original lowering cells; only the second program
    /// starts with fresh lowering contexts. Keep the original lazy program alive
    /// for execution: verification must not silently turn a run into eager mode.
    pub fn verify_lazy(&self, verify_file: fn(&ParsedFile, &ParsedFile)) -> Result<(), String> {
        let Some(plan) = &self.demand_plan else { return Ok(()); };
        plan.force_remaining()?;
        // A warm load's plan may cover only the rebuilt suffix. Replay also
        // needs the contexts of crates retained from the collected image.
        let contexts = self.crates.iter().map(|c| c.context.clone()).collect();
        let complete = self.replay_sources(self.sources.clone(), true, Some(contexts))?;
        let eager = self.replay_sources(self.sources.clone(), true, None)?;
        let actual = complete.program_snapshot();
        let expected = eager.program_snapshot();
        if actual != expected {
            let detail = actual.lines().zip(expected.lines()).enumerate().find(|(_, (a, b))| a != b)
                .map(|(line, (a, b))| format!("\nfirst difference at snapshot line {}:\nlazy: {a}\neager: {b}", line + 1)).unwrap_or_default();
            let source = complete.files.iter().zip(&eager.files).enumerate().find(|(_, (a, b))| a.src[..] != b.src[..])
                .map(|(i, (a, b))| {
                    let a = String::from_utf8_lossy(&a.src);
                    let b = String::from_utf8_lossy(&b.src);
                    let difference = a.split_whitespace().zip(b.split_whitespace()).enumerate().find(|(_, (a, b))| a != b)
                        .map(|(token, (a, b))| format!(" at token {}: lazy {a:?}, eager {b:?}", token + 1)).unwrap_or_default();
                    format!("\nfirst differing source: {}{difference}", complete.file_paths[i])
                }).unwrap_or_default();
            return Err(format!("RELAX_LAZY_VERIFY: complete program items, IDs, resolutions, or diagnostics differ from eager{detail}{source}"));
        }
        if complete.file_paths != eager.file_paths { return Err("RELAX_LAZY_VERIFY: file order differs from eager".into()); }
        for (left, right) in complete.files.iter().zip(&eager.files) { verify_file(left, right); }
        // Compare the actual lazy result as well. Completing the graph must not
        // mask a changed macro expansion, a missing import, or a different binding.
        let reached: std::collections::BTreeSet<_> = self.file_paths.iter().cloned().collect();
        let mut occurrences = std::collections::BTreeMap::new();
        for (file_index, (path, file)) in self.file_paths.iter().zip(&self.files).enumerate() {
            let krate = self.file_crate[file_index];
            let occurrence = occurrences.entry((krate, path)).or_insert(0);
            let Some((i, _)) = eager.file_paths.iter().enumerate().filter(|(i, p)| *p == path && eager.file_crate[*i] == krate).nth(*occurrence) else {
                return Err(format!("RELAX_LAZY_VERIFY: lazy-only file {path}"));
            };
            *occurrence += 1;
            verify_file(file, &eager.files[i]);
        }
        let deferred = self.deferred_bindings();
        let expected = eager.resolution_snapshot(&reached, None, &deferred);
        let actual = self.resolution_snapshot(&reached, Some(&expected), &Default::default());
        if actual != expected {
            let first = actual.iter().find(|(key, values)| expected.get(*key) != Some(*values));
            let detail = first.map(|(key, values)| format!("\n{key}\nlazy: {values:?}\neager: {:?}", expected.get(key))).unwrap_or_default();
            return Err(format!("RELAX_LAZY_VERIFY: a reached module resolves differently from eager{detail}"));
        }
        let errors: Vec<_> = eager.errors.iter().filter(|error| reached.iter().any(|path| error.starts_with(path))).collect();
        if self.errors.iter().collect::<Vec<_>>() != errors {
            return Err("RELAX_LAZY_VERIFY: reached-file diagnostics differ from eager".into());
        }
        if self.session.options.rs_lazy && self.language_snapshot() != eager.language_snapshot() {
            return Err("RELAX_LAZY_VERIFY: global language items or their diagnostics differ from eager".into());
        }
        let (reached, total) = plan.counts();
        eprintln!("rust-lazy-verify: passed; reached={reached} total={total}; items, IDs, ASTs, resolutions, diagnostics and available indexes match");
        Ok(())
    }

    fn language_snapshot(&self) -> (Vec<Option<String>>, Vec<String>) {
        let mut items = crate::lang_items::LangItems::default();
        let mut errors = Vec::new();
        let defs = (0..self.defs.len()).map(|i| DefId(i as u32)).collect::<Vec<_>>();
        items.collect(self, &defs, &mut errors);
        let items = items.items.iter().map(|d| d.map(|id| {
            let def = self.def(id);
            format!("{} {} {}", self.def_path(id), self.file_paths[def.file as usize], def.item.0)
        })).collect();
        (items, errors)
    }

    /// Module key -> (names whose import the selection deferred, a glob deferred).
    fn deferred_bindings(&self) -> std::collections::BTreeMap<String, (std::collections::BTreeSet<String>, bool)> {
        let mut out = std::collections::BTreeMap::<String, (std::collections::BTreeSet<String>, bool)>::new();
        for &(m, name) in &self.deferred_imports {
            let entry = out.entry(self.def_path(self.mods[m as usize].def)).or_default();
            match name { Some(name) => { entry.0.insert(self.syms.str(name).to_owned()); } None => entry.1 = true }
        }
        out
    }

    fn resolution_snapshot(&self, files: &std::collections::BTreeSet<String>, expected: Option<&std::collections::BTreeMap<String, Vec<String>>>,
        deferred: &std::collections::BTreeMap<String, (std::collections::BTreeSet<String>, bool)>) -> std::collections::BTreeMap<String, Vec<String>> {
        let key = |id: DefId| {
            if id == NO_DEF { return "none".to_owned(); }
            let d = self.def(id);
            format!("{} {:?} {} {} {}", self.def_path(id), d.kind, d.krate, self.file_paths.get(d.file as usize).map_or("", String::as_str), d.item.0)
        };
        let mut out = std::collections::BTreeMap::<_, Vec<_>>::new();
        for m in &self.mods {
            if !self.file_paths.get(m.file as usize).is_some_and(|p| files.contains(p)) { continue; }
            let module = key(m.def);
            // A deferred module's declaration still belongs to its reached parent
            // file. Its empty placeholder scope is excluded using eager's file map.
            if expected.is_some_and(|e| !e.contains_key(&module)) { continue; }
            // The lazy program's deferred imports bound nothing: compare the rest.
            let (skip, skip_globs) = deferred.get(&self.def_path(m.def)).map_or((None, false), |(names, globs)| (Some(names), *globs));
            let own = self.def_path(m.def);
            // Only import bindings can be deferred; the module's own items stay.
            let kept = |name: Sym, def: Option<DefId>| !skip.is_some_and(|names| names.contains(self.syms.str(name)))
                || def.is_some_and(|def| def != NO_DEF && self.def_path(def) == format!("{own}::{}", self.syms.str(name)));
            let mut bindings = Vec::new();
            for (ns, names) in ["type", "value", "macro"].iter().zip([&m.types, &m.values, m.macros()]) {
                for (name, def) in names { if kept(*name, Some(*def)) { bindings.push(format!("{ns} {} {}", self.syms.str(*name), key(*def))); } }
            }
            for (def, vis) in m.globs() { if !skip_globs || self.def(*def).kind != DefKind::Mod || files.contains(self.file_paths.get(self.mods[self.def(*def).sub as usize].file as usize).map_or("", String::as_str)) { bindings.push(format!("glob {} {}", vis.map_or_else(|| "pub".to_owned(), |v| key(self.mods[v as usize].def)), key(*def))); } }
            for (def, public) in m.anon_traits() { bindings.push(format!("trait {public} {}", key(*def))); }
            for (&(name, types), &flags) in m.extra.iter().flat_map(|e| &e.import_pub) {
                if kept(name, None) {
                    let vis = flags & (IMPORT_PUB | IMPORT_RESTRICTED);
                    let target = m.import_vis_get(&(name, types)).map(|v| key(self.mods[v as usize].def));
                    bindings.push(format!("visibility {} {types} {vis} {target:?}", self.syms.str(name)));
                }
            }
            bindings.sort();
            out.entry(module).or_default().push(format!("{bindings:?}"));
        }
        out
    }

    fn program_snapshot(&self) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        for d in &self.defs {
            let _ = writeln!(out, "{:?} {} {:?} {} {} {} {} {} {}", d.kind, d.name, d.parent, d.file, d.item.0, d.sub, d.is_pub, d.krate, d.scope);
        }
        for m in &self.mods {
            let _ = writeln!(out, "module {:?} {:?} {} {:?} {} {} {:?} {:?}", m.def, m.lexical_parent, m.normal, m.parent_mod, m.krate, m.file, m.globs(), m.anon_traits());
            for ns in [&m.types, &m.values, m.macros()] {
                let mut entries: Vec<_> = ns.iter().collect(); entries.sort_by_key(|(s, _)| **s);
                let _ = writeln!(out, "{:?}", entries);
            }
            let mut vis: Vec<_> = m.extra.iter().flat_map(|e| &e.import_pub).collect(); vis.sort_by_key(|(s, _)| **s);
            let mut restricted: Vec<_> = m.extra.iter().flat_map(|e| &e.import_vis).collect(); restricted.sort_by_key(|(s, _)| **s);
            let _ = writeln!(out, "{:?} {:?}", vis, restricted);
        }
        for i in &self.imports {
            let _ = writeln!(out, "{} {} {:?} {:?} {} {} {} {} {}", i.module, i.global, i.segs, i.bind, i.glob, i.is_pub, i.done, i.file, i.pos);
        }
        for i in &self.impls {
            let _ = writeln!(out, "impl {:?} {} {} {} {:?}", i.def, i.file, i.item.0, i.module, i.items);
        }
        let mut item_defs: Vec<_> = self.item_defs.iter().collect(); item_defs.sort_by_key(|(k, _)| **k);
        let mut block_mods: Vec<_> = self.block_mods.iter().collect(); block_mods.sort_by_key(|(k, _)| **k);
        let mut block_owner: Vec<_> = self.block_owner.iter().collect(); block_owner.sort_by_key(|(k, _)| **k);
        let _ = writeln!(out, "traits {:?}\nvariants {:?}\nitems {:?}\nblocks {:?}\nowners {:?}\nlanguage {:?}",
            self.traits.iter().collect::<Vec<_>>(), self.variants.iter().collect::<Vec<_>>(), item_defs, block_mods, block_owner, self.language_snapshot());
        let _ = writeln!(out, "{:?}\n{:?}\n{:?}", self.syms.names().collect::<Vec<_>>(), self.file_paths, self.errors);
        out
    }

    /// A file of crate `krate` at its publication (final: cfg-stripped, its sources bound, its
    /// speculative parse accepted): its image is written and its arrays become slices of the
    /// mapping before it is shared, so its parse arrays leave the heap here. The registry's
    /// authored bytes for the file become a view of the image too, and the read snapshots of
    /// every context sharing the registry drop their copy (preload workers and lazy expansion
    /// bind the first context, not the file's own crate's).
    /// `imaged`: the parse worker wrote `pf`'s image already (write_image), only the rest is left.
    fn map_image(&self, path: &str, krate: u32, pf: &mut ParsedFile, imaged: bool) {
        let Some(sink) = &self.front_sink else { return };
        if !imaged {
            if pf.image.is_some() { return; }
            let _profile = crate::load_profile::span(self.session.runtime.profile, "front-image-write", path);
            if write_image(sink, path, pf) == 0 { return; }
        }
        self.share_mapped_source(path, krate, pf);
    }

    /// Once the registry accepts the immutable prefix, no read snapshot needs a second copy.
    pub fn share_mapped_source(&self, path: &str, krate: u32, pf: &ParsedFile) {
        if let (Some(src), Some(c)) = (pf.src.to_source_bytes(pf.src_len as usize), self.crates.get(krate as usize)) {
            if c.context.sources().map_authored_bytes(path, src) {
                let key = crate::vfs::ReadSnapshot::key(path);
                // (a load's contexts share one snapshot: the distinct ones are a handful)
                let mut reads: Vec<*const crate::vfs::ReadSnapshot> = Vec::new();
                for c in &self.crates {
                    let snapshot = c.context.read_snapshot();
                    let p = std::sync::Arc::as_ptr(snapshot);
                    if !reads.contains(&p) { reads.push(p); snapshot.release(&key); }
                }
            }
        }
    }

    fn load_file(&mut self, path: &str, edition: u16, krate: u32) -> Result<u32, String> {
        load_step();
        crate::why::event("load", path, 0, "", None);
        let _profile = crate::load_profile::span(self.session.runtime.profile, "load-file", path);
        // a check's committed version of the module being loaded (a file declared as two
        // modules is two versions; a module new to the edit takes the path's last)
        if let Some(&(_, f)) = self.check_files.as_ref().and_then(|m| m.get(path)).and_then(|of| of.iter().find(|(m, _)| *m == self.cur_mod_path).or(of.last())) { return Ok(f); }
        let kname = if (krate as usize) < self.crates.len() { self.syms.str(self.crates[krate as usize].name).to_string() } else { String::new() };
        let std_file = matches!(kname.as_str(), "core" | "alloc" | "std");
        if std_file && self.std_from_shared {
            if let Some(sp) = shared_std_wait(path) {
                let cfg = &self.crates[krate as usize].cfg.set;
                if sp.edition == edition && &sp.cfg == cfg && sp.mod_path == self.cur_mod_path && sp.used.replays(&self.macros, &kname, path) {
                    if !sp.used.local.is_empty() || !sp.used.uses.is_empty() {
                        let table = std::sync::Arc::make_mut(&mut self.macros);
                        for d in &sp.used.local {
                            table.push(d.clone());
                        }
                        if !sp.used.uses.is_empty() {
                            table.add_exp_uses(&kname, sp.used.uses.iter().map(|(k, v)| (k.clone(), v.clone())));
                        }
                    }
                    for &(lo, hi) in &sp.idents {
                        self.syms.intern_bytes(sp.pf.bytes(lo, hi));
                    }
                    if self.record_front && !self.cur_image {
                        let prep = FilePrep { idents: sp.idents.clone(), blocks: sp.blocks.clone(), lines: sp.lines };
                        self.front_files.push((krate, self.files.len(), crate::crate_image::file_meta(path, &self.cur_mod_path, &sp.pf, &sp.used, &prep, true)));
                    }
                    self.files.push(sp.pf.clone());
                    self.note_file(self.files.len() - 1);
                    self.file_paths.push(path.to_string());
                    self.exec_profile_file(self.file_paths.len() as u32 - 1);
                    self.file_crate.push(krate);
                    self.file_blocks.push(sp.blocks.clone());
                    self.lines_loaded += sp.lines;
                    return Ok(self.files.len() as u32 - 1);
                }
            }
        }
        let mut ahead = None;
        // the bytes of the image the worker wrote for `ahead`'s parse (0: none)
        let mut ahead_image = 0usize;
        let mut pre_defs = None;
        // (numbers of its identifiers, from the worker that made `ahead`)
        let mut names = Vec::new();
        let mut src = None;
        let mut verify_image = None;
        let tr = crate::preload::trace();
        let tl = std::time::Instant::now();
        let mut why = "none";
        let pre = if self.pending.remove(&(self.cur_ahead, path.to_string())) { self.pool.as_ref().map(|p| p.take_in_scope(&self.session, self.cur_ahead, path, Some(self.macros.clone()))).transpose()?.flatten() } else { None };
        // All file results were validated before this crate was published. A missing result
        // or changed module path here is an invariant violation, never a silent partial parse.
        assert!(!self.cur_image || pre.is_some(), "crate image omitted loaded file {}", path);
        if let Some(result) = pre {
            let x = result.file;
            if let Some(error) = x.error { return Err(error); }
            if self.cur_image {
                assert_eq!(x.mod_path, self.cur_mod_path, "crate image module path: {}", path);
                assert!(x.parsed.is_some() && x.prep.is_some(), "incomplete crate image file {}", path);
            }
            verify_image = x.verify;
            why = if x.parsed.is_none() {
                "pmhost"
            } else if x.mod_path != self.cur_mod_path {
                "modpath"
            } else {
                "replay"
            };
            match x.parsed {
                Some((pf, used)) if x.mod_path == self.cur_mod_path && used.replays(&self.macros, &kname, path)
                    && used.asks_hold(&self.macros, &kname, path, &mut self.foreign_walks) => {
                    why = "preloaded";
                    ahead_image = x.image_bytes;
                    pre_defs = result.pre_defs;
                    names = result.names;
                    ahead = Some((pf, used, x.prep, x.derive_failures));
                }
                Some((mut pf, _)) => {
                    PARSE_AGAIN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    // (the source out of the worker's image is copied: the image stays the run store's)
                    src = Some(std::mem::take(&mut pf.src).into_authored_vec(x.src_len));
                }
                None => {
                    PARSE_AGAIN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
            // Every rejection, including small files below boot-trace-file's
            // timing threshold, needs an attributable reason on the next run.
            if tr && ahead.is_none() {
                eprintln!("boot-trace-reparse: {path} ({why}) speculative_module={:?} published_module={:?}", x.mod_path, self.cur_mod_path);
            }
        }
        let (mut pf, mut used, mut prep, mut derive_failures) = match ahead {
            Some(x) => x,
            None => {
                // the macro prescan read and lexed most files already
                let (src, pre) = match (src, self.prelexed.remove(path)) {
                    (Some(s), _) => (s, None),
                    (None, Some((s, t, m))) => (s, Some(crate::lexer::LexToks::from_aos_with_meta(&t, m))),
                    (None, None) => (self.crates[krate as usize].context.read_source(path)?.src.to_vec(), None),
                };
                if let Some(version) = self.adding_to {
                    let c = &self.crates[krate as usize];
                    if let Some(e) = crate::preload::new_file_imports(path, &self.cur_mod_path, &kname, c.root_path(), edition, &c.cfg, &src, &c.context) {
                        std::sync::Arc::make_mut(&mut self.macros).apply_import_edit(&e);
                        self.import_versions.entry(version).or_default().push(e);
                    }
                }
                let bctx = std::rc::Rc::new(crate::builtins::FileCtx::new(&kname, path, &self.cur_mod_path, &self.crates[krate as usize].cfg).with_env(self.crates[krate as usize].env.clone()));
                let (parsed, failures) = crate::macro_reg::capture_derive_failures(|| {
                    self.crates[krate as usize].context.parse_input(src, pre, edition,
                        Some(crate::macros::MacroScope::new(self.macros.clone())), bctx, crate::parser::lazy_auto())
                });
                let (pf, used) = parsed?;
                (pf, used.unwrap(), None, failures)
            }
        };
        // A lookup that found no definition of the table may name one an expansion writes in a
        // file the load reaches later or defers (`#[macro_use] mod defs;` before the call, its
        // macro_rules! written by a macro): the crate's outline (the demand plan's expansion of
        // its module tree) has it. Parse again with the outline's definitions of those names
        // when one changes a lookup this parse made. They are this file's parse table only:
        // the load publishes each definition when it reaches its file.
        let mut parse_table = self.macros.clone();
        let mut outline = None;
        while !self.cur_image {
            // (a name the crate defines already is one its textual scope does not reach here, one
            // a `use .. as` of the crate binds resolves through that import, and a built-in's is
            // no macro_rules!: no outline changes those, and the load does not wait for the plan.
            // An import the scan kept under its own name because its first segment could be a
            // crate, `pub use other::{Subtag, subtag};` beside `mod other;`, is none of another
            // crate's when that segment names no crate: the name is still the outline's to find)
            let through_import = |n: &String| parse_table.aliases.get(&kname).and_then(|a| a.get(n)).is_some_and(|(first, orig)| {
                orig != n || parse_table.crates.contains_key(first) || parse_table.crates.get(&kname).is_some_and(|c| c.externs.contains_key(first))
            });
            let mut missing = used.failed_lookups(|first| {
                parse_table.crates.contains_key(first) || parse_table.crates.get(&kname).is_some_and(|c| c.externs.contains_key(first))
            });
            missing.retain(|n| !parse_table.defs.get(n).is_some_and(|defs| defs.iter().any(|d| d.krate == kname)) && !used.local.iter().any(|d| &d.name == n)
                && !through_import(n)
                && !BUILTIN_MACROS.contains(&n.as_str()) && crate::builtins::macro_def_for(&kname, n).is_none());
            if missing.is_empty() { break; }
            let defs = outline.get_or_insert_with(|| self.pool.as_ref().and_then(|p| p.outline_macros(self.cur_ahead)));
            if tr { eprintln!("boot-trace-outline: {path} unresolved {missing:?}, outline {:?}", defs.as_ref().map(|d| d.iter().filter(|d| missing.contains(&d.name)).map(|d| format!("{}@{}:{}", d.name, d.def_file, d.def_pos)).collect::<Vec<_>>())); }
            let Some(defs) = defs else { break };
            // Share the incoming table until an outline actually changes it.
            let mut table = parse_table.clone();
            let mut added = false;
            for d in defs.iter().filter(|d| missing.contains(&d.name) && d.def_file != path) {
                if !table.defs.get(&d.name).is_some_and(|known| known.iter().any(|k| k.krate == d.krate && k.def_file == d.def_file && k.def_pos == d.def_pos)) {
                    std::sync::Arc::make_mut(&mut table).push(d.clone());
                    added = true;
                }
            }
            // A missing name may be one an expansion of another file binds: `pub use internal as
            // name;` written beside the `macro_rules! internal` it generates (icu_locale_core's
            // impl_tinystr_subtag!: `subtag!`, called in modules declared before `subtags`). The
            // outline has those imports as well: take the ones of the missing names, and the
            // definitions they name.
            if let Some(uses) = self.pool.as_ref().and_then(|p| p.outline_expansions(self.cur_ahead)) {
                let known = table.exp_uses.get(&kname).cloned().unwrap_or_default();
                let renames: Vec<_> = uses.iter()
                    .filter(|(key, to)| missing.contains(&key.1) && known.get(*key).is_none_or(|have| to.iter().any(|u| !have.contains(u))))
                    .map(|(key, to)| (key.clone(), to.clone())).collect();
                for (_, to) in &renames {
                    for u in to {
                        let Some(target) = u.path.last() else { continue };
                        for d in defs.iter().filter(|d| &d.name == target && d.def_file != path) {
                            if !table.defs.get(&d.name).is_some_and(|known| known.iter().any(|k| k.krate == d.krate && k.def_file == d.def_file && k.def_pos == d.def_pos)) {
                                std::sync::Arc::make_mut(&mut table).push(d.clone());
                            }
                        }
                    }
                }
                if !renames.is_empty() {
                    std::sync::Arc::make_mut(&mut table).add_exp_uses(&kname, renames);
                    added = true;
                }
            }
            if !added || used.replays(&table, &kname, path) { break; }
            let bctx = std::rc::Rc::new(crate::builtins::FileCtx::new(&kname, path, &self.cur_mod_path, &self.crates[krate as usize].cfg).with_env(self.crates[krate as usize].env.clone()));
            let (parsed, failures) = crate::macro_reg::capture_derive_failures(|| {
                self.crates[krate as usize].context.parse_input(pf.src[..pf.src_len as usize].to_vec(), None, edition,
                    Some(crate::macros::MacroScope::new(table.clone())), bctx, crate::parser::lazy_auto())
            });
            let (fresh, uses) = parsed?;
            derive_failures = failures;
            parse_table = table;
            pf = fresh;
            used = uses.unwrap();
            prep = None;
            pre_defs = None;
            names.clear();
            PARSE_AGAIN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if tr { eprintln!("boot-trace-reparse: {path} (outline macros) {missing:?}"); }
        }
        // Attribute/item expansions can export macros used by an earlier signature.
        // Revisit that parse only when publishing its own macro surface changes a
        // recorded lookup. Rebuild from the incoming table so discarded expansions
        // cannot leave stale definitions behind.
        let incoming = parse_table.clone();
        while pf.ast.tys.iter().any(|t| matches!(t, Ty::Mac(_))) {
            let mut table = incoming.clone();
            for d in &used.local {
                if !table.defs.get(&d.name).is_some_and(|defs| defs.iter().any(|known| std::sync::Arc::ptr_eq(known, d))) {
                    std::sync::Arc::make_mut(&mut table).push(d.clone());
                }
            }
            if !used.uses.is_empty() { std::sync::Arc::make_mut(&mut table).add_exp_uses(&kname, used.uses.clone()); }
            if used.replays(&table, &kname, path) { break; }
            let bctx = std::rc::Rc::new(crate::builtins::FileCtx::new(&kname, path, &self.cur_mod_path, &self.crates[krate as usize].cfg).with_env(self.crates[krate as usize].env.clone()));
            let (parsed, failures) = crate::macro_reg::capture_derive_failures(|| {
                self.crates[krate as usize].context.parse_input(pf.src[..pf.src_len as usize].to_vec(), None, edition,
                    Some(crate::macros::MacroScope::new(table.clone())), bctx, crate::parser::lazy_auto())
            });
            let (fresh, uses) = parsed?;
            derive_failures = failures;
            parse_table = table;
            pf = fresh;
            used = uses.unwrap();
            prep = None;
            pre_defs = None;
            names.clear();
            PARSE_AGAIN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if tr && tl.elapsed().as_secs_f64() > 0.002 {
            eprintln!("boot-trace-file: {:.1} ms {} ({})", tl.elapsed().as_secs_f64() * 1e3, path, why);
        }
        let _publish = crate::load_profile::span(self.session.runtime.profile, "file-publication", path);
        pf.bind_sources(path, &self.sources)?;
        // Deferred calls were not expanded by the worker. They must see the table at this
        // file's actual collection point, plus the body's captured local definitions/imports.
        let prep = match prep {
            Some(p) => p,
            None => prepare_file(&mut pf, &self.crates[krate as usize].cfg),
        };
        if let Some(verify) = verify_image {
            let bctx = std::rc::Rc::new(crate::builtins::FileCtx::new(&kname, path, &self.cur_mod_path, &self.crates[krate as usize].cfg).with_env(self.crates[krate as usize].env.clone()));
            let (parsed, _) = crate::macro_reg::capture_derive_failures(|| {
                self.crates[krate as usize].context.parse_input(pf.src[..pf.src_len as usize].to_vec(), None, edition,
                    Some(crate::macros::MacroScope::new(parse_table.clone())), bctx, crate::parser::lazy_auto())
            });
            let (mut fresh, fused) = parsed.unwrap_or_else(|e| panic!("front verify parse {}: {:?}", path, e));
            fresh.bind_sources(path, &self.sources).expect("front verify sources");
            let fprep = prepare_file(&mut fresh, &self.crates[krate as usize].cfg);
            if pf.part.get().is_some() { let _ = fresh.part(&self.crates[krate as usize].cfg); }
            verify(&pf, &fresh);
            assert_eq!(crate::crate_image::encode(&used), crate::crate_image::encode(&fused.unwrap()), "front MacroUse: {}", path);
            assert_eq!(crate::crate_image::encode(&prep), crate::crate_image::encode(&fprep), "front FilePrep: {}", path);
        }
        if self.record_front && !self.cur_image {
            self.front_files.push((krate, self.files.len(), crate::crate_image::file_meta(path, &self.cur_mod_path, &pf, &used, &prep, false)));
        }
        let mut idents = Vec::with_capacity(prep.idents.len());
        for (i, &(lo, hi)) in prep.idents.iter().enumerate() {
            let number = names.get(i).map_or(crate::preload::NO_LOAD_NAME, |&n| n);
            let known = self.load_syms.get(number as usize).copied().unwrap_or(crate::def_collector::NO_SYM);
            idents.push(if known != crate::def_collector::NO_SYM { known } else {
                let sym = self.syms.intern_bytes(pf.bytes(lo, hi));
                if number != crate::preload::NO_LOAD_NAME {
                    if self.load_syms.len() <= number as usize { self.load_syms.resize(number as usize + 1, crate::def_collector::NO_SYM); }
                    self.load_syms[number as usize] = sym;
                }
                sym
            });
        }
        // (a parse published as its worker made it keeps the image the worker wrote; one made again
        // here is written by map_image, and the worker's stays unreferenced in the run store)
        let imaged = ahead_image > 0 && pf.image.is_some();
        if imaged {
            crate::preload::WORKER_IMAGES_USED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            crate::preload::WORKER_IMAGE_BYTES_USED.fetch_add(ahead_image as u64, std::sync::atomic::Ordering::Relaxed);
        }
        self.map_image(path, krate, &mut pf, imaged);
        let pf = std::sync::Arc::new(pf);
        // a std file of the program's load: the proc-macro world takes it from here
        if std_file && !self.std_from_shared && SHARING.load(std::sync::atomic::Ordering::Acquire) {
            shared_std_put(path, SharedParse { pf: pf.clone(), used: used.clone(), idents: prep.idents.clone(), blocks: prep.blocks.clone(), lines: prep.lines, edition, cfg: self.crates[krate as usize].cfg.set.clone(), mod_path: self.cur_mod_path.clone() });
        }
        // the file's definitions, in load order: what later files and crates see (the parse's
        // tables go first: a table still shared is copied whole by make_mut)
        drop(incoming);
        drop(parse_table);
        if !used.local.is_empty() || !used.uses.is_empty() {
            let table = std::sync::Arc::make_mut(&mut self.macros);
            for d in used.local {
                table.push(d);
            }
            if !used.uses.is_empty() {
                table.add_exp_uses(&kname, used.uses);
            }
        }
        crate::macro_reg::commit_derive_failures(derive_failures);
        self.files.push(pf);
        self.note_file(self.files.len() - 1);
        let file_id = self.files.len() as u32 - 1;
        if let Some(plans) = pre_defs { self.file_pre_defs.insert(file_id, crate::def_collector::PreFile::new(plans, idents)); } else { self.file_pre_defs.remove(&file_id); }
        self.file_paths.push(path.to_string());
        self.exec_profile_file(self.file_paths.len() as u32 - 1);
        self.file_crate.push(krate);
        self.file_blocks.push(prep.blocks);
        self.lines_loaded += prep.lines;
        Ok(self.files.len() as u32 - 1)
    }

    /// Hot reload: parses `src` as the next version of file `old` without changing anything
    /// the running program reads (the macro definitions it makes are applied by commit_version).
    /// The new version gets its own file index when committed, so every expression-id keyed
    /// thing of the old version (closure and coroutine types, checked bodies, code positions)
    /// keeps meaning the old text: old code finishes on the old AST, new code never collides
    /// with it.
    pub fn parse_version(&self, old: u32, path: &str, src: Vec<u8>) -> Result<FileVersion, String> {
        self.parse_snapshot(old, path).parse(src)
    }

    /// The module a file is the source of (not an inline module in it).
    fn file_module(&self, file: u32) -> Option<u32> {
        self.reload_files().mods.get(&file).into_iter().flatten().copied().find(|&m| self.mods[m as usize].lexical_parent.is_none())
    }

    /// The module path a file was loaded under (module_path!()): its module's, the crate's
    /// name for a crate root.
    fn file_module_path(&self, file: u32) -> String {
        match self.file_module(file).map(|m| &self.mods[m as usize]) {
            Some(m) if m.def.0 != u32::MAX && (m.def.0 as usize) < self.defs.len() && self.defs[m.def.0 as usize].kind == DefKind::Mod && self.defs[m.def.0 as usize].file != file => {
                self.def_path(m.def)
            }
            _ => self.syms.str(self.crates[self.file_crate[file as usize] as usize].name).to_string(),
        }
    }

    pub fn parse_snapshot(&self, old: u32, path: &str) -> ParseSnapshot {
        let edition = self.files[old as usize].edition;
        let krate = self.file_crate[old as usize];
        let kname = self.syms.str(self.crates[krate as usize].name).to_string();
        let own_module = self.file_module(old);
        let dir = own_module.map_or_else(|| dir_of(path).to_string(), |m| self.module_source_directory(m).0);
        let mod_path = self.file_module_path(old);
        let mut macros = self.macros.clone();
        let root = self.crates[krate as usize].root_path();
        if macros.crates.get(&kname).is_some_and(|c| c.src != root) {
            if let Some(context) = macros.crates.values().find(|c| c.src == root).cloned() {
                std::sync::Arc::make_mut(&mut macros).crates.insert(kname.clone(), context);
            }
        }
        ParseSnapshot { old, path: path.to_string(), edition, kname, mod_path, dir, root: root.to_string(), together: Vec::new(),
            cfg: self.crates[krate as usize].cfg.clone(), macros,
            reuse: self.parse_reuse.get(&old).cloned().unwrap_or_default(),
            previous: Some(self.files[old as usize].clone()), context: self.crates[krate as usize].context.clone(), line_origins: Default::default() }
    }

    /// A parse of a NEW file that becomes child module `child` of module `parent` (makepad
    /// inspect's probes and `eval`: code compiled in a module's scope): the parent's crate,
    /// edition, cfg and macro table; `module_path!()` names the child.
    pub fn child_parse_snapshot(&self, parent: u32, child: &str, path: &str) -> ParseSnapshot {
        let krate = self.mods[parent as usize].krate;
        let kname = self.syms.str(self.crates[krate as usize].name).to_string();
        let normal = self.mods[parent as usize].normal;
        let mod_path = format!("{}::{}", self.def_path(self.mods[normal as usize].def), child);
        ParseSnapshot { old: self.mods[normal as usize].file, path: path.to_string(), edition: self.crates[krate as usize].edition, kname, mod_path,
            dir: dir_of(path).to_string(), root: self.crates[krate as usize].root_path().to_string(), together: Vec::new(),
            cfg: self.crates[krate as usize].cfg.clone(), macros: self.macros.clone(), reuse: Default::default(), previous: None,
            context: self.crates[krate as usize].context.clone(), line_origins: Default::default() }
    }

    /// Adds `v` (a child_parse_snapshot parse) as a new private module `name` of module `parent`
    /// and collects its items there: it is the parent's child, so the parent's private items,
    /// imports and `crate::` / `super::` paths are its own as for any child module; `name` is
    /// not bound in the parent (nothing of the program can name it). The parent's names are in
    /// scope unqualified through a glob of the parent (what `use super::*;` gives a child).
    /// Returns (module, file). The caller resolves the imports it added (resolve_imports_added).
    pub fn add_child_module(&mut self, parent: u32, name: &str, v: FileVersion) -> Result<(u32, u32), String> {
        let parent = self.mods[parent as usize].normal;
        let krate = self.mods[parent as usize].krate;
        for &(lo, hi) in &v.idents {
            self.syms.intern_bytes(&v.pf.src[lo as usize..hi as usize]);
        }
        let table = std::sync::Arc::make_mut(&mut self.macros);
        for d in v.macros {
            table.push(d);
        }
        self.crates[krate as usize].context = v.context;
        let mut pf = v.pf;
        self.map_image(&v.path, krate, &mut pf, false);
        self.files.push(std::sync::Arc::new(pf));
        self.note_file(self.files.len() - 1);
        self.file_paths.push(v.path);
        self.exec_profile_file(self.file_paths.len() as u32 - 1);
        self.file_crate.push(krate);
        self.file_blocks.push(v.blocks);
        let f = self.files.len() as u32 - 1;
        let sym = self.syms.intern(name);
        let pdef = self.mods[parent as usize].def;
        let d = self.add_def(Def { kind: DefKind::Mod, name: sym, parent: pdef, file: f, item: ItemId(0), sub: 0, is_pub: false, krate, scope: parent });
        let m = self.new_module(d, Some(parent), None, krate, f);
        self.defs[d.0 as usize].sub = m;
        let normal = self.mods[m as usize].normal;
        self.mods[m as usize].globs_mut().push((pdef, Some(normal)));
        if self.imports_done {
            self.forget_bindings();
        }
        let dir = dir_of(&self.file_paths[f as usize]).to_string();
        let items: Vec<ItemId> = self.files[f as usize].ast.root_items.iter().copied().collect();
        self.collect_items(f, &items, m, &dir, false)?;
        Ok((m, f))
    }

    /// Item-level macro calls of crate `krate` no macro resolved at their parse, expanded again
    /// now that every file of the crate is loaded (its expansions' macro_rules! and imports are in
    /// the table), to a fixpoint -- what rustc's resolve/expand loop does for macros an expansion
    /// later in the crate defines or re-exports (makepad-draw's DrawShader derive: the chain
    /// through a base shader's `pub use ..::ancestry as Base;` in another file). A call text is
    /// parsed again in its module and its items are collected there; what still names no macro
    /// is an error (rustc: cannot find macro).
    fn expand_pending(&mut self, krate: u32, edition: u16) {
        let sess = &self.session.clone();
        let kname = self.syms.str(self.crates[krate as usize].name).to_string();
        let mut rounds = 0;
        loop {
            let pend: Vec<(u32, ItemId, u32, String, bool)> = {
                let (mine, other): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending_macs).into_iter().partition(|p| self.mods[p.2 as usize].krate == krate);
                self.pending_macs = other;
                mine
            };
            if pend.is_empty() {
                return;
            }
            rounds += 1;
            let mut still = Vec::new();
            let mut progress = false;
            for (file, iid, module, dir, mod_rs) in pend {
                if rounds > 16 {
                    still.push((file, iid, module, dir, mod_rs));
                    continue;
                }
                let (text, path) = {
                    let f = &self.files[file as usize];
                    let it = f.ast.item(iid);
                    (f.bytes(it.lo, it.hi).to_vec(), self.file_paths[file as usize].clone())
                };
                let mod_path = self.def_path(self.mods[module as usize].def);
                let cfg = self.crates[krate as usize].cfg.clone();
                let bctx = std::rc::Rc::new(crate::builtins::FileCtx::new(&kname, &path, &mod_path, &cfg).with_env(self.crates[krate as usize].env.clone()));
                let parsed = crate::parser::parse_owned_ctx(sess, text, None, edition, Some(crate::macros::MacroScope::new(self.macros.clone())), &kname, Some(bctx), false);
                let Ok((mut pf, used)) = parsed else {
                    still.push((file, iid, module, dir, mod_rs));
                    continue;
                };
                let used = used.unwrap();
                let items = pf.ast.root_items.clone();
                // the same call again: nothing new resolves it yet
                if items.len() == 1 && matches!(pf.ast.item(items[0]).kind, ItemKind::Mac(_)) {
                    still.push((file, iid, module, dir, mod_rs));
                    continue;
                }
                progress = true;
                let prep = prepare_file(&mut pf, &cfg);
                for &(lo, hi) in &prep.idents {
                    self.syms.intern_bytes(pf.bytes(lo, hi));
                }
                let table = std::sync::Arc::make_mut(&mut self.macros);
                for d in used.local {
                    table.push(d);
                }
                if !used.uses.is_empty() {
                    table.add_exp_uses(&kname, used.uses);
                }
                self.front_macro_fragments.insert(self.files.len());
                self.map_image(&path, krate, &mut pf, false);
                self.files.push(std::sync::Arc::new(pf));
                self.note_file(self.files.len() - 1);
                self.file_paths.push(path);
                self.exec_profile_file(self.file_paths.len() as u32 - 1);
                self.file_crate.push(krate);
                self.file_blocks.push(prep.blocks);
                let nf = self.files.len() as u32 - 1;
                if let Err(e) = self.collect_items(nf, &items, module, &dir, mod_rs) {
                    self.errors.push(e);
                }
                // Late-expanded macros inside a body block run after `def_collector` has
                // already walked the enclosing fn/const/static. Reparent their items to the
                // block's owning definition so duplicate-item and visibility checks scope
                // them to this block rather than the enclosing module.
                if self.mods[module as usize].lexical_parent.is_some() {
                    if let Some(&owner) = self.block_owner.get(&module) {
                        for &it in &items {
                            if let Some(&d) = self.item_defs.get(&(nf, it.0)) {
                                self.defs[d.0 as usize].parent = owner;
                            }
                        }
                    }
                }
            }
            if !progress {
                for (file, iid, _, _, _) in still {
                    let f = &self.files[file as usize];
                    let it = f.ast.item(iid);
                    let name = match &it.kind {
                        ItemKind::Mac(m) => f.ast.segs(f.ast.row(*m).path.segs).last().map(|sg| f.seg_text(*sg).to_string()).unwrap_or_default(),
                        _ => String::new(),
                    };
                    self.errors.push(self.record_uncoded_error(file, it.lo, "macro", format!("cannot find macro `{}` in this scope", name)));
                }
                return;
            }
            self.pending_macs.extend(still);
        }
    }

    /// Names imports bind to macros: an import whose last segment is a macro_rules! name, then
    /// (to a fixpoint) one whose last segment such an import binds. Macros resolve at their call
    /// (macros.rs); these imports name nothing in the type / value namespaces.
    fn macro_import_binds(&self) -> crate::fxhash::HashSet<Sym> {
        // The macro sources stay fixed while aliases propagate. Only names bound by
        // imports belong in the result, even if a source name is already interned.
        let registered = crate::macro_reg::registered_macro_names();
        let sources: crate::fxhash::HashSet<Sym> = BUILTIN_MACROS.iter().copied()
            .chain(crate::builtins::names()).filter_map(|s| self.syms.get(s))
            .chain(registered.iter().chain(self.macros.defs.keys()).filter_map(|s| self.syms.get(s)))
            .collect();
        let mut set: crate::fxhash::HashSet<Sym> = crate::fxhash::HashSet::default();
        // (module, name) bindings known to be macros
        let mut bound: crate::fxhash::HashSet<(u32, Sym)> = crate::fxhash::HashSet::default();
        loop {
            let mut grew = false;
            for im in &self.imports {
                let (Some(b), Some((_, last))) = (im.bind, im.segs.last()) else { continue };
                if im.glob || !(set.contains(last) || sources.contains(last)) || bound.contains(&(im.module, b)) {
                    continue;
                }
                // a path through a module of a crate (not its root) names a macro only when that
                // module has an import binding it (a macro is not an item of the module it is
                // written in): `pub use self::nu;` in `mod m` finds nothing
                if im.segs.len() > 1 {
                    let krate = self.mods[im.module as usize].krate;
                    let edition = self.crates[krate as usize].edition;
                    if let Some(parent) = self.resolve_mod_path(im.module, im.global, &im.segs[..im.segs.len() - 1], edition < 2018, true) {
                        let pd = self.def(parent);
                        if pd.kind == DefKind::Mod && self.crates[pd.krate as usize].root_mod != pd.sub && !bound.contains(&(pd.sub, *last)) {
                            continue;
                        }
                    }
                }
                bound.insert((im.module, b));
                set.insert(b);
                grew = true;
            }
            if !grew {
                return set;
            }
        }
    }

    /// Memory report: the per-occurrence name memos (entries, bytes).
    pub fn memo_mem_lines(&self) -> Vec<(String, u64)> {
        let mut out = Vec::new();
        let mut push = |name: &str, (n, b): (usize, usize)| out.push((format!("program {} ({})", name, n), b as u64));
        let uses = |v: &MemoUses| v.as_ref().map_or(0, |u| u.len() * std::mem::size_of::<MemoUse>());
        push("scope_cache", self.scope_cache.mem_stats(|_, v| uses(&v.1)));
        push("glob_cache", self.glob_cache.mem_stats(|_, v| uses(&v.1) + v.2.as_ref().map_or(0, |n| std::mem::size_of_val(&**n) + n.iter().map(|x| std::mem::size_of_val(x) + x.1.len()).sum::<usize>())));
        push("trait_bind_cache", self.trait_bind_cache.mem_stats(|_, v| 40 + v.capacity() * std::mem::size_of::<TraitBinding>()));
        push("trait_scope", self.trait_scope.mem_stats(|_, v| 64 + v.capacity() * 5));
        out
    }

    /// The name-resolution memo tables (what resolving a path or a glob found, and the trait
    /// scopes) are dropped: derived from the collected tables, they refill on use, as after a
    /// restore. The entries go to `retired` (the caller frees them outside its locks). Safety
    /// as for `reclaim_caches`.
    pub unsafe fn detach_caches(&self, retired: &mut Vec<Box<dyn Send>>) {
        retired.push(Box::new(self.glob_cache.detach()));
        retired.push(Box::new(self.scope_cache.detach()));
        retired.push(Box::new(self.trait_bind_cache.detach()));
        retired.push(Box::new(self.trait_scope.detach()));
    }

    /// Frees the name-resolution cache tables earlier clears retired (hot reload and run-time
    /// loads clear them on every edit or load; each retired table is ~0.5 MB). Safety: no
    /// front-end reader may run (the caller holds the front-end write lock and the unit lock).
    pub unsafe fn reclaim_caches(&self) {
        self.glob_cache.reclaim();
        self.scope_cache.reclaim();
        self.trait_bind_cache.reclaim();
        self.trait_scope.reclaim();
    }

    /// A module's bindings changed: what name lookups and the traits in scope answered goes.
    fn forget_bindings(&self) {
        self.scope_cache.clear();
        self.trait_bind_cache.clear();
        self.trait_scope.clear();
    }

    /// Hot reload: makes a parsed version current. `pairs`: (old item, new item) for every item
    /// both versions have (reload.rs pairs them by identity). Returns the version's file index;
    /// every def of `old` (and its module, impl, item and block-module entries) now refers to it.
    /// The old file stays loaded for the code, types and bodies made from it.
    /// Whether file `f` is a version a live edit committed (`edit_versions`).
    pub fn is_edit_version(&self, f: u32) -> bool {
        self.edit_versions.contains(&f)
    }

    /// File version `f`'s number among its file's versions (the one loaded first is 0, then each
    /// version an edit committed, in commit order), and the number of the current one.
    pub fn version_number(&self, f: u32) -> (usize, usize) {
        let first = self.first_version(f);
        let now = self.edit_current.get(&first).copied().unwrap_or(first);
        let number = |v: u32| if v == first { 0 } else { 1 + self.edit_versions.iter().filter(|&&e| self.first_version(e) == first).position(|&e| e == v).unwrap_or(0) };
        (number(f), number(now))
    }

    /// Whether a live edit committed a file version, current or not (a refused or rolled-back
    /// version stays loaded): the program's tables are no longer the boot's.
    pub fn has_edit_versions(&self) -> bool {
        !self.edit_versions.is_empty()
    }

    /// Per boot file a live edit gave a version: the version current now.
    pub fn current_versions(&self) -> &HashMap<u32, u32> {
        &self.edit_current
    }

    /// The files of the modules live edits added (a new `mod x;` loaded its file after the boot,
    /// by the edit or by the post-boot loader later) that are in the program's text now: each as
    /// (the index it was loaded at, its version current now). With the boot files they are the
    /// text the code cache's keys follow after an edit (cache.rs keys_follow_text).
    pub fn edit_added_files(&self) -> Vec<(u32, u32)> {
        let first = |f: u32| self.edit_boot.get(&f).copied().unwrap_or(f);
        let mut out: Vec<(u32, u32)> = Vec::new();
        for &m in &self.edit_mods {
            let md = &self.mods[m as usize];
            // (an inline module's file is its parent's; a module whose file is not loaded yet has
            // none of its own)
            let f = first(md.file);
            if (f as usize) < self.boot_files || f as usize >= self.files.len() || f == first(self.def(md.def).file) {
                continue;
            }
            if self.module_in_text(m) && !out.iter().any(|x| x.0 == f) {
                out.push((f, self.edit_current.get(&f).copied().unwrap_or(f)));
            }
        }
        out.sort_unstable();
        out
    }

    /// Whether named module `m` is in the program's text now: the `mod` item of each module up to
    /// one a boot file declares is in its file's current version, and binds the module there (an
    /// edit that removed it, or was refused, unbound it).
    fn module_in_text(&self, m: u32) -> bool {
        let mut m = m;
        for _ in 0..256 {
            let md = &self.mods[m as usize];
            let Some(parent) = md.parent_mod else { return true };
            let d = self.def(md.def);
            if !self.is_current_version(d.file) || self.mods[parent as usize].types.get(&d.name) != Some(&md.def) {
                return false;
            }
            if (self.edit_boot.get(&d.file).copied().unwrap_or(d.file) as usize) < self.boot_files {
                return true;
            }
            m = self.mods[parent as usize].normal;
        }
        false
    }

    /// The file an edit's version `f` is a version of: the one loaded first (a boot file, or one
    /// loaded after the boot); `f` itself when no edit made it.
    pub fn first_version(&self, f: u32) -> u32 {
        self.edit_boot.get(&f).copied().unwrap_or(f)
    }

    /// Whether file `f` is the version current now: a boot file no edit replaced, or the version
    /// an edit made current (a replaced, refused or rolled-back version is not).
    pub fn is_current_version(&self, f: u32) -> bool {
        if self.edit_versions.is_empty() { return true; }
        let boot = self.first_version(f);
        self.edit_current.get(&boot).copied().unwrap_or(boot) == f
    }

    /// The current version of a source path, optionally in one crate.
    pub fn current_file_by_path(&self, path: &str, krate: Option<u32>) -> Option<usize> {
        self.file_paths.iter().enumerate().position(|(i, p)| p == path && self.is_current_version(i as u32)
            && krate.is_none_or(|k| self.file_crate.get(i) == Some(&k)))
    }

    pub fn is_live_def(&self, d: DefId) -> bool {
        let def = self.def(d);
        if !self.is_current_version(def.file) { return false; }
        // Recollection leaves old definitions as modules pointing at the crate root.
        if def.kind == DefKind::Mod {
            if let Some(c) = self.crates.get(def.krate as usize) {
                if c.root_mod == def.sub && self.mods.get(def.sub as usize).is_some_and(|m| m.def != d) { return false; }
            }
        }
        true
    }

    pub fn is_live_mod(&self, m: u32) -> bool {
        let Some(md) = self.mods.get(m as usize) else { return false };
        if !self.is_current_version(md.file) || md.def == NO_DEF || !self.is_live_def(md.def) { return false; }
        if md.lexical_parent.is_none() { self.def(md.def).sub == m }
        else { self.block_owner.get(&m).is_none_or(|&owner| self.is_live_def(owner)) }
    }

    pub fn commit_version(&mut self, v: FileVersion, pairs: &[(u32, u32)]) -> Result<u32, String> {
        self.commit_version_inner(v, pairs, false, None)
    }

    /// commit_version for a transaction whose declaration pass is scoped to the crates that
    /// can see it (def_collector::lower_legacy_const_generics_in, lead decision 52 R1).
    pub fn commit_version_in(&mut self, v: FileVersion, pairs: &[(u32, u32)], visible: &[bool]) -> Result<u32, String> {
        self.commit_version_inner(v, pairs, false, Some(visible))
    }

    /// Body edit, after classification proved scopes/items unchanged. Finish the
    /// transaction with lower_body_declarations before publishing to readers.
    pub fn commit_body_version(&mut self, v: FileVersion, pairs: &[(u32, u32)]) -> Result<u32, String> {
        self.commit_version_inner(v, pairs, true, None)
    }

    fn commit_version_inner(&mut self, v: FileVersion, pairs: &[(u32, u32)], same_scopes: bool, visible: Option<&[bool]>) -> Result<u32, String> {
        let old = v.old;
        let t_save = std::time::Instant::now();
        let mut declarations = DeclarationState::save(self, old, same_scopes, visible);
        let save_ms = t_save.elapsed().as_secs_f64() * 1e3;
        // Old ASTs stay alive for running frames, but old reuse entries do not.
        self.parse_reuse.remove(&old);
        self.parse_reuse.insert(self.files.len() as u32, v.reuse);
        if !same_scopes {
            self.scope_cache.clear();
        }
        for &(lo, hi) in &v.idents {
            self.syms.intern_bytes(&v.pf.src[lo as usize..hi as usize]);
        }
        let new = self.files.len() as u32;
        let krate = self.file_crate[old as usize];
        let name = self.crates[krate as usize].name;
        let mod_path = self.file_module_path(old);
        let shared = self.file_paths.iter().enumerate().any(|(i, p)| p == &v.path && self.is_current_version(i as u32)
            && self.file_crate[i] != krate && self.crates[self.file_crate[i] as usize].name == name);
        let table = std::sync::Arc::make_mut(&mut self.macros);
        declarations.macro_defs = table.replace_file_defs(self.syms.str(name), &v.path, &mod_path, v.macros, shared);
        if let Some(e) = v.imports {
            table.apply_import_edit(&e);
            self.import_versions.insert(new, vec![e]);
        }
        let fwd: HashMap<u32, u32> = pairs.iter().copied().collect();
        // Block ids shift with an edit. Carry the module only when its items and their members pair.
        let mut by_items: HashMap<Vec<u32>, u32> = HashMap::default();
        'blocks: for (b, (items, _)) in self.file_blocks[old as usize].iter() {
            if items.is_empty() { continue; }
            let Some(&m) = self.block_mods.get(&(old, *b)) else { continue };
            let mut key = Vec::with_capacity(items.len());
            block_item_ids(&self.files[old as usize].ast, items, &mut key);
            for id in &mut key {
                let Some(&new_id) = fwd.get(id) else { continue 'blocks };
                *id = new_id;
            }
            by_items.insert(key, m);
        }
        for (b, (items, _)) in v.blocks.iter() {
            if !items.is_empty() {
                let mut key = Vec::with_capacity(items.len());
                block_item_ids(&v.pf.ast, items, &mut key);
                if let Some(&m) = by_items.get(&key) {
                    self.block_mods.insert((new, *b), m);
                }
            }
        }
        let krate = self.file_crate[old as usize];
        self.source_versions.entry(old).or_insert_with(|| self.crates[krate as usize].context.clone());
        self.source_versions.insert(new, v.context.clone());
        self.edit_versions.push(new);
        let boot = self.edit_boot.get(&old).copied().unwrap_or(old);
        self.edit_boot.insert(new, boot);
        self.edit_current.insert(boot, new);
        self.crates[krate as usize].context = v.context;
        let mut pf = v.pf;
        self.map_image(&v.path, krate, &mut pf, false);
        self.files.push(std::sync::Arc::new(pf));
        self.note_file(self.files.len() - 1);
        self.file_paths.push(v.path);
        self.exec_profile_file(self.file_paths.len() as u32 - 1);
        self.file_crate.push(krate);
        self.file_blocks.push(v.blocks);
        self.retarget_file(old, new, pairs);
        // items added inside a body a paired item already has (`use` in a fn or closure body,
        // a nested fn or const): their blocks get anonymous modules as at load
        self.declaration_versions.insert(new, declarations);
        let body_added = self.body_added.len();
        let first_body_def = self.defs.len();
        if let Err(error) = self.collect_new_body_blocks(new, pairs) {
            self.body_added.truncate(body_added);
            self.revert_version(old, new, pairs);
            return Err(error);
        }
        let t_collect = std::time::Instant::now();
        let collected = self.collect_version_definitions(new, !same_scopes, true, visible);
        if std::env::var_os("RELAX_COMMIT_TRACE").is_some() {
            eprintln!("commit-trace: save {:.2} ms, collect definitions {:.2} ms, rest {:.2} ms", save_ms, t_collect.elapsed().as_secs_f64() * 1e3, t_save.elapsed().as_secs_f64() * 1e3 - save_ms - t_collect.elapsed().as_secs_f64() * 1e3);
        }
        if let Err(error) = collected {
            self.body_added.truncate(body_added);
            self.revert_version(old, new, pairs);
            return Err(error);
        }
        // Link fresh body-block impl items to their trait items as at load, unless a scope change already linked them.
        if same_scopes && self.body_added.len() > body_added {
            let seeing = self.crates_seeing_files([new].into_iter());
            crate::assoc::collect_loaded(self, first_body_def, &seeing);
        }
        Ok(new)
    }

    /// `fresh`: `file` is a version index commit_version just made, so no node is keyed by it
    /// yet. `visible`: the crates RPITIT synthesis covers (assoc::collect_in; None: all).
    fn collect_version_definitions(&mut self, file: u32, synthesize: bool, fresh: bool, visible: Option<&[bool]>) -> Result<(), String> {
        crate::def_collector::flush_new_defs(self);
        if !fresh {
            self.node_id_to_def_id.retain(|(f, _), _| *f != file);
            self.def_id_to_node_id.retain(|_, (f, _)| *f != file);
        }
        // (the file's defs from the per-file index: no scan of the program's tables)
        for d in self.defs_in_file(file).to_vec() {
            let d = DefId(d);
            self.collected_definitions.remove(&d);
            self.legacy_call_names.remove(&d);
            self.repeat_expr_counts.remove(&d);
            self.body_defs.clear(d, file);
        }
        self.def_disambiguators.retain(|(d, _, _), _| self.defs[d.0 as usize].file != file);
        let mut owners = Vec::new();
        for item in 0..self.files[file as usize].ast.items.len() as u32 {
            if let Some(&def) = self.item_defs.get(&(file, item)) { owners.push((item, def)); }
        }
        owners.sort_unstable_by_key(|(item, _)| *item);
        for (_, def) in owners {
            // Variant owners must exist before collecting their fields/discriminants.
            if self.def(def).kind == DefKind::Enum { self.add_variants(def); }
            crate::def_collector::collect_definitions(self, def)?;
        }
        if synthesize { crate::assoc::collect_in(self, visible); }
        Ok(())
    }

    /// The crates that can see an edit of `files`: theirs and their transitive dependents
    /// (a crate names only its own items and its dependencies').
    pub fn crates_seeing_files(&self, files: impl Iterator<Item = u32>) -> Vec<bool> {
        let mut dependents = vec![Vec::new(); self.crates.len()];
        for (c, krate) in self.crates.iter().enumerate() {
            for &(_, dep) in &krate.deps {
                dependents[dep as usize].push(c);
            }
        }
        let mut visible = vec![false; self.crates.len()];
        let mut todo = Vec::new();
        for file in files {
            let c = self.file_crate[file as usize] as usize;
            if !visible[c] {
                visible[c] = true;
                todo.push(c);
            }
        }
        while let Some(c) = todo.pop() {
            for &dep in &dependents[c] {
                if !visible[dep] {
                    visible[dep] = true;
                    todo.push(dep);
                }
            }
        }
        visible
    }

    /// Called once after all body-only versions have been committed under the
    /// front write lock. Unchanged owners retain their resolution results.
    /// `files`: the versions the transaction committed. Only the owners defined in them moved to
    /// another file; every other owner's result already describes its file.
    pub fn lower_body_declarations(&mut self, changed: &[DefId], files: &[u32]) -> usize {
        let owners: Vec<DefId> = files.iter().flat_map(|&f| self.defs_in_file(f).iter().map(|&d| DefId(d)))
            .filter(|d| self.legacy_const_args.contains_key(d) && !changed.contains(d)).collect();
        for owner in owners {
            crate::def_collector::retarget_legacy_owner(self, owner);
        }
        crate::def_collector::lower_legacy_const_owners(self, changed)
    }

    /// Hot reload: a refused patch (or a rolled-back one) points every def of `new` back at
    /// `old` (the version stays loaded, unused). `pairs` as given to commit_version.
    pub fn revert_version(&mut self, old: u32, new: u32, pairs: &[(u32, u32)]) {
        if let Some(&boot) = self.edit_boot.get(&new) {
            if old == boot { self.edit_current.remove(&boot); } else { self.edit_current.insert(boot, old); }
        }
        if let Some(context) = self.source_versions.get(&old) {
            self.crates[self.file_crate[old as usize] as usize].context = context.clone();
        }
        self.parse_reuse.remove(&new);
        self.rsim_ext_cache.clear();
        self.forget_bindings();
        for e in self.import_versions.remove(&new).unwrap_or_default().into_iter().rev() {
            std::sync::Arc::make_mut(&mut self.macros).apply_import_edit(&e.undone());
        }
        let back: Vec<(u32, u32)> = pairs.iter().map(|&(a, b)| (b, a)).collect();
        self.retarget_file(new, old, &back);
        self.collect_version_definitions(old, false, false, None).expect("previously collected definition body");
        if let Some(saved) = self.declaration_versions.remove(&new) { saved.restore(self); }
    }

    /// Hot reload: collects items a new file version added. `items`: (item, where it goes):
    /// `Ok(module)` for a module-level item, `Err(impl def)` for an associated item of an existing
    /// impl. Returns the new defs (names bound in their modules, impls registered).
    /// The variant defs of enum `d` from its item's text (a live edit, M10): a running variant
    /// keeps its def by name wherever the text now puts it (its index, `sub`, follows; code
    /// type-checked before the edit names a variant by its def), and an added one gets a new def.
    /// Reload compares the result with its running AdtT snapshot. Returns the list the enum had,
    /// for `restore_variants` on a refusal.
    pub fn add_variants(&mut self, d: DefId) -> Vec<DefId> {
        let (file, item, sub, dkrate, dscope) = {
            let df = self.def(d);
            (df.file, df.item, df.sub, df.krate, df.scope)
        };
        let li = sub as usize;
        let had: Vec<DefId> = self.variants.get(li).cloned().unwrap_or_default();
        let names: Vec<Ident> = match &self.files[file as usize].ast.item(item).kind {
            ItemKind::Enum(r) => { let ast = &self.files[file as usize].ast; ast.list(ast.row(*r).variants).iter().map(|x| x.name).collect() }
            _ => return had,
        };
        let Some(_) = self.variants.get(li) else { return had };
        let (krate, scope) = had.first().map_or((dkrate, dscope), |&v0| (self.def(v0).krate, self.def(v0).scope));
        let mut list: Vec<DefId> = Vec::with_capacity(names.len());
        for (vi, n) in names.iter().enumerate() {
            let name = self.ident(file, *n);
            let vd = match had.iter().copied().find(|v| self.defs[v.0 as usize].name == name && !list.contains(v)) {
                Some(v) => v,
                None => self.add_def(Def { kind: DefKind::Variant, name, parent: d, file, item, sub: vi as u32, is_pub: true, krate, scope }),
            };
            self.defs[vd.0 as usize].sub = vi as u32;
            list.push(vd);
        }
        self.variants[li] = list;
        had
    }

    /// Undoes `add_variants` (a refused edit): enum `d` has the variant defs `had` again, each at
    /// its index.
    pub fn restore_variants(&mut self, d: DefId, had: &[DefId]) {
        let li = self.def(d).sub as usize;
        for (vi, v) in had.iter().enumerate() {
            self.defs[v.0 as usize].sub = vi as u32;
        }
        if let Some(v) = self.variants.get_mut(li) {
            *v = had.to_vec();
        }
    }

    pub fn add_items(&mut self, file: u32, items: &[(ItemId, Result<u32, DefId>)]) -> Result<Vec<DefId>, String> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        self.adding_to = Some(file);
        let added = self.collect_added_items(file, items);
        self.adding_to = None;
        added
    }

    fn collect_added_items(&mut self, file: u32, items: &[(ItemId, Result<u32, DefId>)]) -> Result<Vec<DefId>, String> {
        let first = self.defs.len();
        for &(iid, at) in items {
            match at {
                Ok(module) => {
                    let (dir, mod_rs) = self.module_source_directory(module);
                    self.collect_items(file, &[iid], module, &dir, mod_rs)?;
                }
                Err(owner) => {
                    let krate = self.defs[owner.0 as usize].krate;
                    let module = self.defs[owner.0 as usize].scope;
                    if let Some(ad) = self.collect_assoc(file, iid, owner, krate, module)? {
                        // an impl's item, or a trait's: after the items it has (their places in
                        // the trait's vtable stay)
                        let sub = self.defs[owner.0 as usize].sub as usize;
                        if self.defs[owner.0 as usize].kind == DefKind::Trait { self.traits[sub].push(ad); } else { self.impls[sub].items.push(ad); }
                        self.collect_body_items(file, iid, module, Some(ad))?;
                        crate::def_collector::collect_definitions(self, ad)?;
                    }
                }
            }
        }
        if self.imports_done {
            self.forget_bindings();
            self.glob_cache.clear(); self.glob_amb_cache.clear(); self.glob_prec_cache.clear();
        }
        // only the crates that can see `file` can see what it added (lead decision 52 R1)
        let visible = self.crates_seeing_files([file].into_iter());
        crate::assoc::collect_in(self, Some(&visible));
        Ok((first as u32..self.defs.len() as u32).map(DefId).collect())
    }

    /// Derive child-module lookup from the published declarations, including
    /// when the program was restored from a collected image (mod_dirs is a
    /// loader cache). Match collect_items' inline and #[path] ownership rules.
    fn module_source_directory(&self, module: u32) -> (String, bool) {
        let module = &self.mods[self.mods[module as usize].normal as usize];
        let path = &self.file_paths[module.file as usize];
        let Some(parent) = module.parent_mod else { return (dir_of(path).into(), true) };
        let def = self.def(module.def);
        let pf = &self.files[def.file as usize];
        let item = pf.ast.item(def.item);
        let mut paths = Vec::new();
        crate::crates::path_attrs_cfg(self.src(def.file), pf.ast.list(item.attrs), &self.crates[module.krate as usize].cfg, &mut paths);
        if matches!(item.kind, ItemKind::Mod(Opt::None)) {
            let mod_rs = !paths.is_empty() || path.ends_with("/mod.rs");
            return (if mod_rs { dir_of(path).into() } else { format!("{}/{}", dir_of(path), stem_of(path)) }, mod_rs);
        }
        let (mut dir, mod_rs) = self.module_source_directory(parent);
        if let Some(authored) = pf.authored_path(item.lo).filter(|p| p != &self.file_paths[def.file as usize]) {
            dir = if mod_rs { dir_of(&authored).into() } else { format!("{}/{}", dir_of(&authored), dir.rsplit('/').next().unwrap_or("")) };
        }
        let child = if let Some(relative) = paths.first() {
            let base = if mod_rs { dir.as_str() } else { dir_of(&self.file_paths[def.file as usize]) };
            crate::crates::join_path(base, relative)
        } else {
            format!("{}/{}", dir, self.syms.str(def.name))
        };
        (child, true)
    }

    /// Recollect one crate from the checker's current file versions. Other crates' ASTs
    /// and definitions stay resident. Old defs remain addressable until the caller drops
    /// their type tables and dependency edges; they are no longer bound in any namespace.
    pub fn recollect_check_crate(&mut self, krate: u32, files: std::collections::HashMap<String, Vec<u32>>) -> Result<Vec<DefId>, String> {
        crate::def_collector::flush_new_defs(self);
        let root = self.crates[krate as usize].root_mod;
        let root_def = self.mods[root as usize].def;
        let path = self.crates[krate as usize].root_path.clone();
        // each version's module path, before the recollection unbinds the crate's modules
        let files: std::collections::HashMap<String, Vec<(String, u32)>> = files.into_iter()
            .map(|(p, of)| { let of = of.into_iter().map(|f| (self.file_module_path(f), f)).collect(); (p, of) }).collect();
        let kname = self.syms.str(self.crates[krate as usize].name).to_string();
        let file = files.get(&path).and_then(|of| of.iter().find(|(m, _)| *m == kname).or(of.last())).map(|&(_, f)| f)
            .ok_or_else(|| format!("missing committed crate root {}", path))?;
        // Imports in dependent crates may still bind an old def (including glob caches).
        for im in &self.imports {
            if let Some(name) = im.bind {
                let m = &mut self.mods[im.module as usize];
                if im.bound & BOUND_TYPES != 0 { m.types.remove(&name); }
                if im.bound & BOUND_VALUES != 0 { m.values.remove(&name); }
            }
        }
        for m in &mut self.mods {
            if let Some(e) = &mut m.extra {
                e.globs.clear(); e.anon_traits.clear(); e.import_pub.clear(); e.import_vis.clear();
            }
        }
        self.imports.retain(|i| self.mods[i.module as usize].krate != krate);
        for i in &mut self.imports { i.done = false; i.bound &= BOUND_INJECTED | BOUND_PREFIX_ONLY | BOUND_SELF_ONLY; }
        let old: Vec<_> = self.defs.iter().enumerate().filter(|(_, d)| d.krate == krate).map(|(i, _)| DefId(i as u32)).collect();
        self.unbind_defs(&old);
        self.impls.retain(|i| self.defs[i.def.0 as usize].krate != krate);
        for (i, imp) in self.impls.iter().enumerate() { self.defs[imp.def.0 as usize].sub = i as u32; }
        for m in &mut self.mods {
            if m.krate == krate {
                m.types.clear(); m.values.clear(); m.extra = None;
            }
        }
        self.item_defs.retain(|_, d| self.defs[d.0 as usize].krate != krate);
        self.node_id_to_def_id.retain(|_, d| self.defs[d.0 as usize].krate != krate);
        self.def_id_to_node_id.retain(|d, _| self.defs[d.0 as usize].krate != krate);
        self.collected_definitions.retain(|d| self.defs[d.0 as usize].krate != krate);
        for d in &old { self.legacy_call_names.remove(d); }
        self.repeat_expr_counts.retain(|d| self.defs[d.0 as usize].krate != krate);
        self.def_disambiguators.retain(|(d, _, _), _| self.defs[d.0 as usize].krate != krate);
        self.child_definitions.retain(|_, d| self.defs[d.0 as usize].krate != krate);
        { let defs = &self.defs; self.body_defs.retain(|d, _| defs[d.0 as usize].krate != krate); }
        self.impl_trait_in_trait_data.retain(|d, _| self.defs[d.0 as usize].krate != krate);
        self.associated_types_for_impl_traits.retain(|d, _| self.defs[d.0 as usize].krate != krate);
        self.opaque_types_defined_by.retain(|d, _| self.defs[d.0 as usize].krate != krate);
        self.opaque_to_rpitit.retain(|d, _| self.defs[d.0 as usize].krate != krate);
        self.trait_item_def_id.retain(|d, t| self.defs[d.0 as usize].krate != krate && self.defs[t.0 as usize].krate != krate);
        self.block_mods.retain(|_, m| self.mods[*m as usize].krate != krate);
        self.block_owner.retain(|_, d| self.defs[d.0 as usize].krate != krate);
        self.pending_macs.retain(|(f, _, _, _, _)| self.file_crate[*f as usize] != krate);
        self.global_asms.retain(|&(f, _, _)| self.file_crate[f as usize] != krate);
        // Tombstones cannot be rediscovered as callable bodies by a later scan.
        for d in old { if d != root_def { self.defs[d.0 as usize].kind = DefKind::Mod; self.defs[d.0 as usize].sub = root; } }
        self.set_def_file(root_def, file);
        self.set_mod_file(root, file);
        let items = self.files[file as usize].ast.root_items.clone();
        let first = self.defs.len();
        self.record_front = false;
        // Import failures are regenerated globally; preserve collection/macro errors
        // belonging to other crates, whose items are not recollected here.
        self.errors.retain(|e| !e.contains(": unresolved import `") && !self.file_paths.iter().zip(&self.file_crate).any(|(p, k)| *k == krate && e.starts_with(p)));
        self.trait_scope.clear();
        self.check_files = Some(files);
        self.imports_done = false;
        let result = self.collect_items(file, &items, root, dir_of(&path), true);
        self.check_files = None;
        result?;
        if self.crates[krate as usize].edition == 2015 {
            let pf = &self.files[file as usize];
            let no_std = pf.ast.root_attrs.iter().any(|a| a.inner && a.toks.hi > a.toks.lo && pf.tok_text(a.toks.lo) == "no_std");
            let inj = self.syms.intern(if no_std { "core" } else { "std" });
            let bound = self.mods[root as usize].types.contains_key(&inj) || self.imports.iter().any(|i| i.module == root && i.bind == Some(inj));
            if bound && self.crates[krate as usize].deps.iter().any(|x| x.0 == inj) { self.report_injected_clash(root, inj); }
            if !bound && self.crates[krate as usize].deps.iter().any(|x| x.0 == inj) {
                self.imports.push(Import { module: root, global: true, segs: vec![(SegKind::Ident, inj)], bind: Some(inj), glob: false, is_pub: false, done: false, file, pos: 0, ext: true, bound: BOUND_INJECTED });
            }
        }
        self.expand_pending(krate, self.crates[krate as usize].edition);
        std::sync::Arc::make_mut(&mut self.macros).seal_crate(&kname);
        let visible = self.crates_seeing_files([file].into_iter());
        self.resolve_imports_in(Some(&visible));
        Ok((first as u32..self.defs.len() as u32).map(DefId).collect())
    }

    /// Hot reload: takes defs out of their module's namespaces (items a version removed, or the
    /// items of a refused version); they stay loaded for the code that already uses them.
    /// Associated items leave their impl's item list.
    pub fn unbind_defs(&mut self, defs: &[DefId]) {
        if defs.is_empty() {
            return;
        }
        if !self.rsim_ext_cache.is_empty() {
            let crates: crate::fxhash::HashSet<_> = defs.iter().map(|&d| self.def(d).krate).collect();
            for k in crates { self.invalidate_rsim_ext_for_crate(k); }
        }
        for &d in defs {
            let def = &self.defs[d.0 as usize];
            let (name, scope, parent) = (def.name, def.scope as usize, def.parent);
            let md = &mut self.mods[scope];
            if md.values.get(&name) == Some(&d) {
                md.values.remove(&name);
            }
            if md.types.get(&name) == Some(&d) {
                md.types.remove(&name);
            }
            if parent.0 != u32::MAX && (parent.0 as usize) < self.defs.len() && self.defs[parent.0 as usize].kind == DefKind::Impl {
                let ii = self.defs[parent.0 as usize].sub as usize;
                if ii < self.impls.len() && self.impls[ii].def == parent {
                    self.impls[ii].items.retain(|x| *x != d);
                }
            }
            // a trait's item leaves its trait (a trait that goes keeps its list: it is unbound)
            if parent.0 != u32::MAX && (parent.0 as usize) < self.defs.len() && self.defs[parent.0 as usize].kind == DefKind::Trait && !defs.contains(&parent) {
                let ti = self.defs[parent.0 as usize].sub as usize;
                if let Some(items) = self.traits.get_mut(ti) { items.retain(|x| *x != d); }
            }
        }
        // a def that took a live def's name in its module (a duplicate, E0428: a refused live
        // edit added it, and its define replaced the binding) gives the name back: without it the
        // running item's name bound nothing after the refusal, and the code that names it kept
        // calling the code of before every later patch of it
        if !self.displaced.is_empty() {
            for &d in defs {
                let Some(was) = self.displaced.remove(&d) else { continue };
                for (module, ns_type, name, w) in was {
                    if defs.contains(&w) || !self.is_current_version(self.defs[w.0 as usize].file) { continue; }
                    let m = &self.mods[module as usize];
                    if (if ns_type { &m.types } else { &m.values }).get(&name).is_none() {
                        self.define(module, ns_type, name, w);
                    }
                }
            }
        }
        self.forget_bindings();
        self.glob_cache.clear(); self.glob_amb_cache.clear(); self.glob_prec_cache.clear();
    }

    /// Hot reload: the imports of the `use` item at `pos` of file `file` go (a removed or edited
    /// `use`): the names they bound to other modules' defs are unbound. Returns the undo record.
    pub fn unbind_use(&mut self, file: u32, pos: u32) -> Vec<UseUndo> {
        if let Some(&k) = self.file_crate.get(file as usize) { self.invalidate_rsim_ext_for_crate(k); }
        let mut out = Vec::new();
        for i in 0..self.imports.len() {
            let im = &self.imports[i];
            if im.file != file || im.pos != pos {
                continue;
            }
            let (m, bind, done, glob, bound) = (im.module, im.bind, im.done, im.glob, im.bound);
            let mut gone = Vec::new();
            // the bindings this import made (an item's own binding, or another import's, stays)
            if let (true, Some(name)) = (done, bind) {
                for (is_type, bit) in [(true, BOUND_TYPES), (false, BOUND_VALUES)] {
                    if bound & bit == 0 {
                        continue;
                    }
                    let md = &mut self.mods[m as usize];
                    let d = if is_type { md.types.remove(&name) } else { md.values.remove(&name) };
                    let (flags, rvis) = md.remove_import(&(name, is_type));
                    if let Some(d) = d {
                        gone.push((is_type, name, d, flags, rvis));
                    }
                }
            }
            // a glob's names are looked up through it (glob_cache): taking it out of the module's
            // list is enough
            self.imports[i].done = true;
            self.imports[i].bind = None;
            self.imports[i].glob = false;
            self.imports[i].bound &= !(BOUND_TYPES | BOUND_VALUES);
            out.push(UseUndo { index: i, module: m, bind, done, glob, bound, gone });
        }
        self.forget_bindings();
        self.glob_cache.clear(); self.glob_amb_cache.clear(); self.glob_prec_cache.clear();
        out
    }

    /// Hot reload: the imports that bound one of `defs` (defs an edit removed, a fn's old def
    /// that a new signature replaced among them) resolve again from their paths, as a fresh run
    /// resolves them: to the def at the path now, or to nothing. Returns the undo record
    /// (`rebind_use`) and the imports that no longer resolve: (file, position, path).
    pub fn reresolve_imports_of(&mut self, defs: &[DefId]) -> (Vec<UseUndo>, Vec<(u32, u32, String)>) {
        let gone_defs: crate::fxhash::HashSet<DefId> = defs.iter().copied().collect();
        let (mut undo, mut again) = (Vec::new(), Vec::new());
        for i in 0..self.imports.len() {
            let im = &self.imports[i];
            let (true, false, Some(name)) = (im.done, im.glob, im.bind) else { continue };
            let (m, bound) = (im.module, im.bound);
            let md = &self.mods[m as usize];
            let hit = (bound & BOUND_TYPES != 0 && md.types.get(&name).is_some_and(|d| gone_defs.contains(d)))
                || (bound & BOUND_VALUES != 0 && md.values.get(&name).is_some_and(|d| gone_defs.contains(d)));
            if !hit {
                continue;
            }
            let mut gone = Vec::new();
            for (is_type, bit) in [(true, BOUND_TYPES), (false, BOUND_VALUES)] {
                if bound & bit == 0 {
                    continue;
                }
                let md = &mut self.mods[m as usize];
                let d = if is_type { md.types.remove(&name) } else { md.values.remove(&name) };
                let (flags, rvis) = md.remove_import(&(name, is_type));
                if let Some(d) = d {
                    gone.push((is_type, name, d, flags, rvis));
                }
            }
            undo.push(UseUndo { index: i, module: m, bind: Some(name), done: true, glob: false, bound, gone });
            self.imports[i].done = false;
            self.imports[i].bound &= !(BOUND_TYPES | BOUND_VALUES | BOUND_SETTLED);
            again.push(i);
        }
        if again.is_empty() {
            return (undo, Vec::new());
        }
        self.rsim_ext_cache.clear();
        self.forget_bindings();
        self.glob_cache.clear(); self.glob_amb_cache.clear(); self.glob_prec_cache.clear();
        // (again is ascending: the imports in index order)
        self.import_fixpoint(&again, &mut |p, i, _| {
            let ok = p.try_import(i);
            if ok { p.imports[i].done = true; }
            ok
        });
        self.rsim_ext_cache.clear();
        self.forget_bindings();
        self.glob_cache.clear(); self.glob_amb_cache.clear(); self.glob_prec_cache.clear();
        let unresolved = again.iter().filter(|&&i| !self.imports[i].done).map(|&i| (self.imports[i].file, self.imports[i].pos, self.import_path(i))).collect();
        (undo, unresolved)
    }

    /// An import's path as written (`crate::w::f`, `w::*`).
    fn import_path(&self, i: usize) -> String {
        let im = &self.imports[i];
        let mut p = String::new();
        for (k, s) in &im.segs {
            if !p.is_empty() {
                p.push_str("::");
            }
            p.push_str(match k {
                SegKind::Crate => "crate",
                SegKind::SelfValue => "self",
                SegKind::Super => "super",
                _ => self.syms.str(*s),
            });
        }
        if im.glob {
            p.push_str("::*");
        }
        p
    }

    /// Undoes `unbind_use` and `reresolve_imports_of` (a refused or rolled-back edit): what the
    /// import binds now goes, what it bound before comes back.
    pub fn rebind_use(&mut self, undo: Vec<UseUndo>) {
        for u in undo.into_iter().rev() {
            let im = &self.imports[u.index];
            if let (true, Some(name)) = (im.done, im.bind) {
                let md = &mut self.mods[u.module as usize];
                if im.bound & BOUND_TYPES != 0 {
                    md.types.remove(&name);
                    md.remove_import(&(name, true));
                }
                if im.bound & BOUND_VALUES != 0 {
                    md.values.remove(&name);
                    md.remove_import(&(name, false));
                }
            }
            let im = &mut self.imports[u.index];
            im.bind = u.bind;
            im.done = u.done;
            im.glob = u.glob;
            im.bound = u.bound;
            for (is_type, name, d, flags, rvis) in u.gone {
                let md = &mut self.mods[u.module as usize];
                if is_type { md.types.insert(name, d); } else { md.values.insert(name, d); }
                md.set_import_pub((name, is_type), flags, rvis);
            }
        }
        self.rsim_ext_cache.clear();
        self.forget_bindings();
        self.glob_cache.clear(); self.glob_amb_cache.clear(); self.glob_prec_cache.clear();
    }

    /// Hot reload: takes out the imports from index `i0` on (a refused edit's `use` items) and
    /// the names they bound (a name bound to a def of another module).
    pub fn unbind_imports_from(&mut self, i0: usize) {
        self.load_graph = None;
        if i0 >= self.imports.len() {
            return;
        }
        let gone: Vec<(u32, Sym, u8)> = self.imports.iter().skip(i0).filter(|im| im.done).filter_map(|im| im.bind.map(|b| (im.module, b, im.bound))).collect();
        self.imports.truncate(i0);
        for (m, name, bound) in gone {
            let md = &mut self.mods[m as usize];
            if bound & BOUND_VALUES != 0 {
                md.values.remove(&name);
                md.remove_import(&(name, false));
            }
            if bound & BOUND_TYPES != 0 {
                md.types.remove(&name);
                md.remove_import(&(name, true));
            }
        }
        self.imports_of_module.clear();
        for (j, im) in self.imports.iter().enumerate() {
            self.imports_of_module.entry(im.module).or_default().push(j as u32);
        }
        self.rsim_ext_cache.clear();
        self.forget_bindings();
        self.glob_cache.clear(); self.glob_amb_cache.clear(); self.glob_prec_cache.clear();
    }

    /// Hot reload: binds defs again (a refused edit that had removed them).
    pub fn rebind_defs(&mut self, defs: &[DefId]) {
        for &d in defs {
            let def = &self.defs[d.0 as usize];
            let (name, scope, kind, parent) = (def.name, def.scope, def.kind, def.parent);
            match kind {
                DefKind::Fn | DefKind::Const | DefKind::Static => self.define(scope, false, name, d),
                DefKind::Struct | DefKind::Union | DefKind::Enum | DefKind::TypeAlias | DefKind::Trait | DefKind::Mod => self.define(scope, true, name, d),
                DefKind::AssocFn | DefKind::AssocConst | DefKind::AssocTy => {
                    let sub = self.defs[parent.0 as usize].sub as usize;
                    let items = match self.defs[parent.0 as usize].kind {
                        DefKind::Impl => Some(&mut self.impls[sub].items),
                        // (the caller restores the trait's order: its vtable's)
                        DefKind::Trait => self.traits.get_mut(sub),
                        _ => None,
                    };
                    if let Some(items) = items.filter(|v| !v.contains(&d)) {
                        items.push(d);
                    }
                }
                _ => {}
            }
        }
        self.rsim_ext_cache.clear();
        self.forget_bindings();
        self.glob_cache.clear(); self.glob_amb_cache.clear(); self.glob_prec_cache.clear();
    }

    fn retarget_file(&mut self, from: u32, to: u32, map: &[(u32, u32)]) {
        let m: HashMap<u32, u32> = map.iter().copied().collect();
        let mut renames: Vec<(DefId, Sym)> = Vec::new();
        let root = self.mods[self.crates[self.file_crate[from as usize] as usize].root_mod as usize].def;
        if self.def(root).file == from { self.set_def_file(root, to); }
        self.reload_files_mut();
        fn reload(p: &mut std::sync::OnceLock<ReloadFiles>) -> &mut ReloadFiles { p.get_mut().unwrap() }
        for di in reload(&mut self.reload).defs.remove(&from).unwrap_or_default() {
            let di = di as usize;
            let d = &self.defs[di];
            let Some(&ni) = m.get(&d.item.0) else {
                reload(&mut self.reload).defs.entry(from).or_default().push(di as u32);
                continue;
            };
            reload(&mut self.reload).defs.entry(to).or_default().push(di as u32);
            let it = &self.files[to as usize].ast.items[ni as usize];
            // generated items are named by their position: the name follows the version
            if matches!(d.kind, DefKind::Const | DefKind::Static) {
                let n = &self.files[to as usize].src[it.name.lo as usize..it.name.hi as usize];
                let n = std::str::from_utf8(n).unwrap_or("").to_string();
                if !n.is_empty() && n.starts_with("__relax_") && self.syms.str(d.name) != n {
                    renames.push((DefId(di as u32), self.syms.intern(&n)));
                }
            }
            // a module's visibility is its text's (an edit may widen it: reload::classify)
            let vis_pub = (d.kind == DefKind::Mod && matches!(it.kind, ItemKind::Mod(_))).then(|| !it.vis().is_private());
            let d = &mut self.defs[di];
            d.file = to;
            d.item = ItemId(ni);
            if let Some(p) = vis_pub { d.is_pub = p; }
            // Recollecting a crate compacts the impl table. A removed
            // definition can still name a slot now owned by another impl.
            if d.kind == DefKind::Impl {
                if let Some(im) = self.impls.get_mut(d.sub as usize).filter(|im| im.def == DefId(di as u32)) {
                    im.file = to;
                    im.item = d.item;
                }
            }
        }
        if !renames.is_empty() { self.scope_cache.clear(); }
        for (d, name) in renames {
            let old = self.defs[d.0 as usize].name;
            let scope = self.defs[d.0 as usize].scope as usize;
            let md = &mut self.mods[scope];
            if md.values.get(&old) == Some(&d) {
                md.values.remove(&old);
                md.values.insert(name, d);
            }
            if md.types.get(&old) == Some(&d) {
                md.types.remove(&old);
                md.types.insert(name, d);
            }
            self.defs[d.0 as usize].name = name;
        }
        for id in reload(&mut self.reload).mods.remove(&from).unwrap_or_default() {
            self.set_mod_file(id, to);
        }
        for (f, item, _) in &mut self.global_asms {
            if *f == from {
                if let Some(&next) = m.get(&item.0) { *f = to; *item = ItemId(next); }
            }
        }
        // An import sits at its `use` item, which a later edit finds it by (unbind_use).
        let (was, now) = (&self.files[from as usize].ast, &self.files[to as usize].ast);
        let moved: HashMap<u32, u32> = m.iter()
            .filter(|(&a, _)| matches!(was.items[a as usize].kind, ItemKind::Use { .. } | ItemKind::ExternCrate(_)))
            .map(|(&a, &b)| (was.items[a as usize].lo, now.items[b as usize].lo)).collect();
        for im in self.imports.iter_mut().filter(|im| im.file == from) {
            if let Some(&pos) = moved.get(&im.pos) { im.file = to; im.pos = pos; }
        }
        for (&a, &b) in m.iter() {
            if let Some(&d) = self.item_defs.get(&(from, a)) {
                self.item_defs.insert((to, b), d);
            }
        }
    }

    fn new_module(&mut self, def: DefId, parent_mod: Option<u32>, lexical_parent: Option<u32>, krate: u32, file: u32) -> u32 {
        let idx = self.mods.len() as u32;
        let normal = match lexical_parent {
            Some(lp) => self.mods[lp as usize].normal,
            None => idx,
        };
        if let Some(r) = self.reload.get_mut() { r.mods.entry(file).or_default().push(idx); }
        if self.adding_to.is_some() && lexical_parent.is_none() { self.edit_mods.push(idx); }
        self.mods.push(Module {
            def,
            lexical_parent,
            normal,
            parent_mod,
            krate,
            file,
            types: SymMap::default(),
            values: SymMap::default(),
            extra: None,
        });
        idx
    }

    pub fn active(&self, file: u32, attrs: &[Attr]) -> bool {
        let krate = self.file_crate[file as usize];
        crate::cfg::active(self.src(file), attrs, &self.crates[krate as usize].cfg)
    }

    fn invalidate_rsim_ext_for_crate(&mut self, krate: u32) {
        if self.rsim_ext_cache.is_empty() { return; }
        if self.crates.iter().any(|c| c.deps.iter().any(|&(_, d)| d == krate)) {
            self.rsim_ext_cache.clear();
        } else {
            self.rsim_ext_cache.retain(|&m, _| self.mods.get(m as usize).is_some_and(|md| md.krate != krate));
        }
    }

    fn define(&mut self, module: u32, ns_type: bool, name: Sym, d: DefId) {
        if self.imports_done {
            self.invalidate_rsim_ext_for_crate(self.mods[module as usize].krate);
            self.scope_cache.clear();
        }
        let m = &mut self.mods[module as usize];
        let was = if ns_type { m.types.insert(name, d) } else { m.values.insert(name, d) };
        if let Some(was) = was.filter(|&w| w != d) {
            self.displaced.entry(d).or_default().push((module, ns_type, name, was));
        }
    }

    /// Collects items of one module body. `dir`: directory for child `mod x;` files.
    fn collect_items(&mut self, file: u32, items: &[ItemId], module: u32, dir: &str, mod_rs: bool) -> Result<(), String> {
        let _profile = crate::load_profile::span(self.session.runtime.profile, "scope-collect", &self.file_paths[file as usize]);
        let krate = self.mods[module as usize].krate;
        let mod_def = self.mods[module as usize].def;
        self.mod_dirs.insert(module, (dir.to_string(), mod_rs));
        let testing = self.crates[krate as usize].cfg.set.iter().any(|x| x == "test");
        for &iid in items {
            let (active, is_test) = self.file_pre_defs.get(&file).and_then(|pre| pre.active(iid)).unwrap_or_else(|| {
                let it = self.files[file as usize].ast.item(iid);
                let attrs = self.files[file as usize].ast.list(it.attrs);
                (self.active(file, attrs), matches!(it.kind, ItemKind::Fn(..)) && crate::cfg::is_test(self.src(file), attrs))
            });
            // a #[test] fn exists only in a test build (rustc's test harness removes it
            // otherwise, before name resolution)
            if !active || is_test && !testing {
                continue;
            }
            self.reject_specialization(file, iid, None, false);
            let it_name = self.files[file as usize].ast.item(iid).name;
            let is_pub = !self.files[file as usize].ast.item(iid).vis().is_private();
            let name = self.item_name(file, iid, it_name);
            // take a cheap descriptor of the kind to avoid holding a borrow
            let kind = item_tag(&self.files[file as usize].ast.item(iid).kind);
            let mk = |kind: DefKind| Def { kind, name, parent: mod_def, file, item: iid, sub: 0, is_pub, krate, scope: module };
            match kind {
                Tag::Fn => {
                    let d = self.add_def(mk(DefKind::Fn));
                    self.item_defs.insert((file, iid.0), d);
                    self.define(module, false, name, d);
                    self.collect_body_items(file, iid, module, Some(d))?;
                }
                Tag::Struct => {
                    let d = self.add_def(mk(DefKind::Struct));
                    self.item_defs.insert((file, iid.0), d);
                    self.define(module, true, name, d);
                    // tuple and unit structs also live in the value namespace
                    if let Some(StructItem { data, .. }) = { let ast = &self.files[file as usize].ast; ast.as_struct(&ast.item(iid).kind) } {
                        if !matches!(data, VariantData::Struct(_)) {
                            self.define(module, false, name, d);
                        }
                    }
                }
                Tag::Union => {
                    let d = self.add_def(mk(DefKind::Union));
                    self.item_defs.insert((file, iid.0), d);
                    self.define(module, true, name, d);
                }
                Tag::Enum => {
                    let d = self.add_def(mk(DefKind::Enum));
                    self.item_defs.insert((file, iid.0), d);
                    self.define(module, true, name, d);
                    let mut vars = Vec::new();
                    let n = match &self.files[file as usize].ast.item(iid).kind {
                        ItemKind::Enum(r) => self.files[file as usize].ast.row(*r).variants.len(),
                        _ => 0,
                    };
                    for vi in 0..n {
                        let vname_id = match &self.files[file as usize].ast.item(iid).kind {
                            ItemKind::Enum(r) => { let ast = &self.files[file as usize].ast; ast.list(ast.row(*r).variants)[vi].name }
                            _ => Ident::default(),
                        };
                        let vname = self.ident(file, vname_id);
                        let vd = self.add_def(Def { kind: DefKind::Variant, name: vname, parent: d, file, item: iid, sub: vi as u32, is_pub: true, krate, scope: module });
                        vars.push(vd);
                    }
                    let li = self.variants.len() as u32;
                    self.variants.push(vars);
                    self.defs[d.0 as usize].sub = li;
                    // items declared in a discriminant expression's block
                    self.collect_body_items(file, iid, module, Some(d))?;
                }
                Tag::Const | Tag::Static => {
                    let k = if kind == Tag::Const { DefKind::Const } else { DefKind::Static };
                    let d = self.add_def(mk(k));
                    self.item_defs.insert((file, iid.0), d);
                    // `const _: () = ...;` defines nothing nameable
                    if self.syms.str(name) != "_" {
                        self.define(module, false, name, d);
                    }
                    self.collect_body_items(file, iid, module, Some(d))?;
                }
                Tag::TypeAlias => {
                    let d = self.add_def(mk(DefKind::TypeAlias));
                    self.item_defs.insert((file, iid.0), d);
                    self.define(module, true, name, d);
                }
                Tag::Trait => {
                    let d = self.add_def(mk(DefKind::Trait));
                    self.item_defs.insert((file, iid.0), d);
                    self.define(module, true, name, d);
                    let sub_items = match &self.files[file as usize].ast.item(iid).kind {
                        ItemKind::Trait(r) => { let ast = &self.files[file as usize].ast; ast.list(ast.row(*r).items).to_vec() }
                        _ => Vec::new(),
                    };
                    let mut list = Vec::new();
                    for si in sub_items {
                        let ad = self.collect_assoc(file, si, d, krate, module)?;
                        if let Some(ad) = ad {
                            list.push(ad);
                        }
                        self.collect_body_items(file, si, module, ad)?;
                        if let Some(d) = ad { crate::def_collector::collect_definitions(self, d)?; }
                    }
                    let ti = self.traits.len() as u32;
                    self.traits.push(list);
                    self.defs[d.0 as usize].sub = ti;
                }
                Tag::Impl => {
                    let d = self.add_def(mk(DefKind::Impl));
                    self.item_defs.insert((file, iid.0), d);
                    let sub_items = match &self.files[file as usize].ast.item(iid).kind {
                        ItemKind::Impl(r) => { let ast = &self.files[file as usize].ast; ast.list(ast.row(*r).items).to_vec() }
                        _ => Vec::new(),
                    };
                    let mut list = Vec::new();
                    for si in sub_items {
                        let ad = self.collect_assoc(file, si, d, krate, module)?;
                        if let Some(ad) = ad {
                            list.push(ad);
                        }
                        self.collect_body_items(file, si, module, ad)?;
                        if let Some(d) = ad { crate::def_collector::collect_definitions(self, d)?; }
                    }
                    let ii = self.impls.len() as u32;
                    self.impls.push(ImplData { def: d, file, item: iid, module, items: list });
                    self.defs[d.0 as usize].sub = ii;
                }
                Tag::Mod => {
                    let d = self.add_def(mk(DefKind::Mod));
                    self.item_defs.insert((file, iid.0), d);
                    self.define(module, true, name, d);
                    let m = self.new_module(d, Some(module), None, krate, file);
                    self.defs[d.0 as usize].sub = m;
                    let sname = self.syms.str(name).to_string();
                    let mut path_attr = Vec::new();
                    crate::crates::path_attrs_cfg(self.src(file), self.files[file as usize].ast.list(self.files[file as usize].ast.item(iid).attrs), &self.crates[krate as usize].cfg, &mut path_attr);
                    let inline = match &self.files[file as usize].ast.item(iid).kind {
                        ItemKind::Mod(Opt::Some(items)) => Some(self.files[file as usize].ast.list(*items).to_vec()),
                        _ => None,
                    };
                    // rustc_builtin_macros source_util.rs `include!` (expand_include): the items of
                    // an included file resolve their `mod x;` in that file's folder, from a mod.rs
                    // or a non-mod.rs file alike (rustc 1.99.1: `mod deep;` in a file client.rs
                    // includes is src/deep.rs, not src/client/deep.rs; relax issue 173)
                    let included;
                    let dir = match self.files[file as usize].authored_path(self.files[file as usize].ast.item(iid).lo) {
                        Some(p) if p != self.file_paths[file as usize] => {
                            included = dir_of(&p).to_string();
                            included.as_str()
                        }
                        _ => dir,
                    };
                    match inline {
                        Some(inner) => {
                            // rustc_expand module.rs mod_dir_path: an inline module's `#[path]` is a folder
                            // relative to the module file's own folder
                            let d2 = if !path_attr.is_empty() {
                                let fdir = if mod_rs { dir.to_string() } else { dir_of(&self.file_paths[file as usize]).to_string() };
                                crate::crates::join_path(&fdir, &path_attr[0])
                            } else { format!("{}/{}", dir, sname) };
                            self.collect_items(file, &inner, m, &d2, true)?;
                        }
                        None => {
                            let base = if mod_rs { dir.to_string() } else { dir.to_string() };
                            let (cands, child_mod_rs): (Vec<String>, bool) = if !path_attr.is_empty() {
                                // Reference [items.mod.outlined.path]: relative to the file's folder, or,
                                // inside inline modules (and mod.rs files: mod_rs), to `dir`, which has
                                // the inline modules' folders in it
                                let fdir = if mod_rs { dir.to_string() } else { dir_of(&self.file_paths[file as usize]).to_string() };
                                let mut v = Vec::new();
                                for pa in &path_attr {
                                    v.push(crate::crates::join_path(&fdir, pa));
                                }
                                (v, true)
                            } else {
                                (vec![format!("{}/{}.rs", base, sname), format!("{}/{}/mod.rs", base, sname)], false)
                            };
                            let mut loaded = false;
                            for c in &cands {
                                let exists = self.check_files.as_ref().map_or(false, |m| m.contains_key(c)) || self.crates[krate as usize].context.exists(c);
                                self.module_probes.push((c.clone(), exists));
                                if self.record_front && !self.cur_image {
                                    self.front_probes[krate as usize].push((c.clone(), exists));
                                }
                                if exists {
                                    // rustc_expand module.rs `default_submod_path`: both `x.rs` and `x/mod.rs` exist
                                    if path_attr.is_empty() && cands.len() == 2 && *c == cands[0] {
                                        let other = &cands[1];
                                        let other_exists = self.check_files.as_ref().map_or(false, |m| m.contains_key(other)) || self.crates[krate as usize].context.exists(other);
                                        self.module_probes.push((other.clone(), other_exists));
                                        if self.record_front && !self.cur_image {
                                            self.front_probes[krate as usize].push((other.clone(), other_exists));
                                        }
                                        if other_exists {
                                            let lo = self.files[file as usize].ast.item(iid).lo;
                                            self.errors.push(self.record_error(file, lo, "resolve", format!("E0761: file for module `{}` found at both \"{}\" and \"{}\"", sname, c, other)));
                                            loaded = true;
                                            break;
                                        }
                                    }
                                    if self.demand_plan.as_ref().is_some_and(|p| p.skips(self.crates[krate as usize].root_path(), self.crates[krate as usize].cfg.holds("test"), c)) {
                                        let is_mod_rs = child_mod_rs || c.ends_with("/mod.rs");
                                        let cdir = if is_mod_rs { dir_of(c).to_string() } else { format!("{}/{}", dir_of(c), stem_of(c)) };
                                        self.skipped_files.insert(m, (c.clone(), cdir, is_mod_rs));
                                        loaded = true;
                                        break;
                                    }
                                    // rustc_expand module.rs: a file that includes itself through `mod` items
                                    let root = self.crates[krate as usize].root_path().to_string();
                                    if *c == root || self.module_load_stack.contains(c) {
                                        let mut chain = vec![root];
                                        chain.extend(self.module_load_stack.iter().cloned());
                                        chain.push(c.clone());
                                        let lo = self.files[file as usize].ast.item(iid).lo;
                                        self.errors.push(self.record_error(file, lo, "collect", format!("circular modules: {}", chain.join(" -> "))));
                                        loaded = true;
                                        break;
                                    }
                                    let edition = self.crates[krate as usize].edition;
                                    self.cur_mod_path = self.def_path(d);
                                    let f = self.load_file(c, edition, krate)?;
                                    self.set_mod_file(m, f);
                                    let is_mod_rs = child_mod_rs || c.ends_with("/mod.rs");
                                    let cdir = if is_mod_rs { dir_of(c).to_string() } else { format!("{}/{}", dir_of(c), stem_of(c)) };
                                    let items = self.files[f as usize].ast.root_items.clone();
                                    self.module_load_stack.push(c.clone());
                                    let collected = self.collect_items(f, &items, m, &cdir, is_mod_rs);
                                    self.module_load_stack.pop();
                                    collected?;
                                    loaded = true;
                                    break;
                                }
                            }
                            if !loaded {
                                // (rustc E0583; the check fails on it)
                                let pos = self.files[file as usize].ast.item(iid).lo;
                                let e = self.record_error(file, pos, "resolve", format!("E0583: file not found for module `{}`", sname));
                                self.errors.push(e);
                                return Err(format!("module file not found: {}", cands[0]));
                            }
                        }
                    }
                }
                Tag::ForeignMod => {
                    let sub_items = match &self.files[file as usize].ast.item(iid).kind {
                        ItemKind::ForeignMod(r) => { let ast = &self.files[file as usize].ast; ast.list(ast.row(*r).items).to_vec() }
                        _ => Vec::new(),
                    };
                    for si in sub_items {
                        if !self.active(file, self.files[file as usize].ast.list(self.files[file as usize].ast.item(si).attrs)) {
                            continue;
                        }
                        self.reject_specialization(file, si, None, true);
        let n = self.files[file as usize].ast.item(si).name;
                        let sn = self.ident(file, n);
                        let ip = !self.files[file as usize].ast.item(si).vis().is_private();
                        let k = match &self.files[file as usize].ast.item(si).kind {
                            ItemKind::Fn(..) => DefKind::ForeignFn,
                            ItemKind::Static(..) => DefKind::ForeignStatic,
                            // rustc_ast_lowering/src/item.rs:672: foreign type declarations.
                            ItemKind::TypeAlias { .. } => DefKind::ForeignTy,
                            _ => continue,
                        };
                        let d = self.add_def(Def { kind: k, name: sn, parent: mod_def, file, item: si, sub: 0, is_pub: ip, krate, scope: module });
                        self.item_defs.insert((file, si.0), d);
                        self.define(module, k != DefKind::ForeignFn && k != DefKind::ForeignStatic, sn, d);
                        crate::def_collector::collect_definitions(self, d)?;
                    }
                }
                Tag::Use => {
                    let (global, tree) = match &self.files[file as usize].ast.item(iid).kind {
                        ItemKind::Use(r) => { let u = self.files[file as usize].ast.row(*r); (u.global, u.tree.clone()) }
                        _ => continue,
                    };
                    let pos = self.files[file as usize].ast.item(iid).lo;
                    let mut prefix = Vec::new();
                    self.flatten_use(file, module, global, &tree, &mut prefix, is_pub, pos);
                }
                Tag::ExternCrate => {
                    // `extern crate foo as bar;` binds `bar` (or `foo`) to the crate root
                    let rename = match &self.files[file as usize].ast.item(iid).kind {
                        ItemKind::ExternCrate(r) => r.get(),
                        _ => None,
                    };
                    let bind = match rename {
                        Some(r) => self.ident(file, r),
                        None => name,
                    };
                    let pos = self.files[file as usize].ast.item(iid).lo;
                    let krate = self.mods[module as usize].krate;
                    // `extern crate self as name;` names this crate (makepad-draw: derive output
                    // written against `makepad_draw::..` also compiles inside makepad-draw)
                    let this = self.syms.str(name) == "self";
                    if this && rename.is_none() && pos < self.files[file as usize].src_len {
                        let e = self.record_uncoded_error(file, pos, "resolve", "`extern crate self;` requires renaming".to_string());
                        self.errors.push(e);
                    }
                    if this && pos < self.files[file as usize].src_len {
                        let f = &self.files[file as usize];
                        let attrs: Vec<Attr> = f.ast.list(f.ast.item(iid).attrs).to_vec();
                        for a in attrs {
                            if a.toks.hi > a.toks.lo && f.tok_text(a.toks.lo) == "macro_use" {
                                let at = f.tok(a.toks.lo).lo;
                                let e = self.record_uncoded_error(file, at, "resolve", "`#[macro_use]` is not supported on `extern crate self`".to_string());
                                self.errors.push(e);
                            }
                        }
                    }
                    if this {
                        self.imports.push(Import { module, global: false, segs: vec![(SegKind::Crate, name)], bind: Some(bind), glob: false, is_pub, done: false, file, pos, ext: true, bound: 0 });
                    } else {
                        self.imports.push(Import { module, global: true, segs: vec![(SegKind::Ident, name)], bind: Some(bind), glob: false, is_pub, done: false, file, pos, ext: true, bound: 0 });
                    }
                    // at the crate root it also names the crate in the extern prelude (rustc:
                    // `extern crate alloc_no_stdlib as alloc;` makes `alloc::..` that crate in
                    // every module, ahead of a sysroot crate of the same name)
                    if rename.is_some() && self.crates[krate as usize].root_mod == module {
                        // build_reduced_graph_for_extern_crate: a macro-expanded `extern crate x as n;`
                        // at the root must not shadow an extern prelude name from `--extern`
                        if !this && self.syms.str(bind) != "_" && pos >= self.files[file as usize].src_len
                            && self.crates[krate as usize].deps.iter().any(|x| x.0 == bind)
                            && !self.imports.iter().any(|i| i.module == module && i.bind == Some(bind) && i.ext && i.pos < self.files[i.file as usize].src_len && i.file == file) {
                            let e = self.record_error(file, pos, "resolve", "macro-expanded `extern crate` items cannot shadow names passed with `--extern`".to_string());
                            self.errors.push(e);
                        }
                        if this {
                            self.crates[krate as usize].deps.insert(0, (bind, krate));
                        } else if let Some(&(_, c)) = self.crates[krate as usize].deps.iter().find(|x| x.0 == name) {
                            self.crates[krate as usize].deps.insert(0, (bind, c));
                        }
                    }
                }
                Tag::MacroRules => {
                    let d = self.add_def(mk(DefKind::MacroRules));
                    // a path names a `macro_rules!` macro only at the crate root, and only when it
                    // is `#[macro_export]`ed (rustc_resolve define_macro: the exported macro is a
                    // root binding; a textual macro has no module path unless a `use` re-exports it)
                    let f = &self.files[file as usize];
                    let exported = f.ast.list(f.ast.item(iid).attrs).iter().any(|a| a.toks.hi > a.toks.lo && f.tok_text(a.toks.lo) == "macro_export");
                    if exported {
                        let root = self.crates[self.mods[module as usize].krate as usize].root_mod;
                        self.mods[root as usize].macros_mut().insert(name, d);
                    }
                }
                Tag::Other => {
                    // an item-level `compile_error!("msg")` (a failed derive or built-in macro
                    // leaves one at its call) is an error at that position
                    let f = &self.files[file as usize];
                    let it = f.ast.item(iid);
                    if let ItemKind::Mac(m) = &it.kind {
                        let m = f.ast.row(*m);
                        let last = f.ast.segs(m.path.segs).last().map(|sg| f.seg_text(*sg).to_string()).unwrap_or_default();
                        if last == "global_asm" && !self.session.options.no_asm {
                            self.global_asms.push((file, iid, module));
                        } else if last == "naked_asm" && !self.session.options.no_asm {
                            self.errors.push(self.record_error(file, it.lo, "lower", "`naked_asm!` is allowed only as the body of a `#[unsafe(naked)]` function".to_string()));
                        } else if last == "global_asm" || last == "naked_asm" {
                            let e = relax_session::options::asm_blocked(&self.file_crate_name(file));
                            self.errors.push(self.record_error(file, it.lo, "lower", e));
                        } else if last == "compile_error" && m.toks.hi > m.toks.lo {
                            let lit = f.tok_text(m.toks.lo);
                            let msg = crate::lit::unescape_str(lit);
                            // rustc words it `error: <msg>` (no code), as for every compile_error!
                            let e = self.record_uncoded_error(file, it.lo, "macro", msg);
                            self.errors.push(e);
                        } else if !BUILTIN_MACROS.contains(&last.as_str()) && crate::builtins::macro_def(&last).is_none() && !crate::macro_reg::has_macro(&last) {
                            // no macro at the parse: maybe one a later expansion makes
                            self.pending_macs.push((file, iid, module, dir.to_string(), mod_rs));
                        }
                    }
                }
            }
            if let Some(&def) = self.item_defs.get(&(file, iid.0)) {
                crate::def_collector::collect_definitions(self, def)?;
            }
        }
        Ok(())
    }

    /// rustc_ast_passes/src/feature_gate.rs:168,374 @8d1a764. The stable
    /// configuration rejects specialization before any solver sees an impl.
    /// `owner`: the trait/impl of an associated item; `foreign`: an extern block item. A free or
    /// foreign fn/const/type alias (foreign static) and a trait item get ForbiddenDefault
    /// (ast_validation.rs:766-777,1518,1681,1720,1750,1779,2069-2078); another free item never
    /// consumes `default` (rustc_parse item.rs:229-247); a `default impl` and an impl item are
    /// the specialization gate (feature_gate.rs:168-176,374-383).
    fn reject_specialization(&mut self, file: u32, item: ItemId, owner: Option<DefId>, foreign: bool) {
        let ast = &self.files[file as usize].ast;
        let it = ast.item(item);
        if !it.is_default() { return; }
        const FORBIDDEN: &str = "`default` is only allowed on items in trait impls";
        let message = match owner {
            None if matches!(it.kind, ItemKind::Impl { .. }) => "E0658: specialization is experimental".to_string(),
            None if matches!(it.kind, ItemKind::Fn(..) | ItemKind::Const(..) | ItemKind::TypeAlias { .. })
                || (foreign && matches!(it.kind, ItemKind::Static(..))) => FORBIDDEN.to_string(),
            None => {
                let descr = match &it.kind {
                    ItemKind::Use { .. } => "`use` import", ItemKind::ExternCrate(_) => "extern crate",
                    ItemKind::Fn(..) => "function", ItemKind::Struct(..) => "struct", ItemKind::Union(..) => "union",
                    ItemKind::Enum(..) => "enum", ItemKind::TypeAlias { .. } => "type alias",
                    ItemKind::Const(..) => "constant item", ItemKind::Static(..) => "static item",
                    ItemKind::Trait { .. } => "trait", ItemKind::TraitAlias(..) => "trait alias",
                    ItemKind::Impl { .. } => "implementation", ItemKind::Mod(_) => "module",
                    ItemKind::ForeignMod(..) => "extern block", ItemKind::MacroRules(_) => "macro definition",
                    ItemKind::Mac(_) => "item macro invocation",
                };
                let article = if matches!(it.kind, ItemKind::ExternCrate(_) | ItemKind::Enum(..) | ItemKind::Impl { .. } | ItemKind::ForeignMod(..) | ItemKind::Mac(_)) { "an" } else { "a" };
                format!("{article} {descr} cannot be `default`")
            }
            // a trait item: ForbiddenDefault, and the gate as for every associated item
            Some(owner) if self.def(owner).kind == DefKind::Trait => {
                let lo = it.lo;
                self.errors.push(self.record_error(file, lo, "collect", FORBIDDEN.to_string()));
                "E0658: specialization is experimental".to_string()
            }
            Some(_) => "E0658: specialization is experimental".to_string(),
        };
        let lo = it.lo;
        self.errors.push(self.record_error(file, lo, "collect", message));
    }

    fn collect_assoc(&mut self, file: u32, si: ItemId, owner: DefId, krate: u32, module: u32) -> Result<Option<DefId>, String> {
        let active = self.file_pre_defs.get(&file).and_then(|pre| pre.active(si)).map(|(active, _)| active)
            .unwrap_or_else(|| self.active(file, self.files[file as usize].ast.list(self.files[file as usize].ast.item(si).attrs)));
        if !active {
            return Ok(None);
        }
        self.reject_specialization(file, si, Some(owner), false);
        let n = self.files[file as usize].ast.item(si).name;
        let name = self.item_name(file, si, n);
        let is_pub = !self.files[file as usize].ast.item(si).vis().is_private();
        let kind = match &self.files[file as usize].ast.item(si).kind {
            ItemKind::Fn(..) => DefKind::AssocFn,
            ItemKind::Const(..) => DefKind::AssocConst,
            ItemKind::TypeAlias { .. } => DefKind::AssocTy,
            _ => return Ok(None),
        };
        let d = self.add_def(Def { kind, name, parent: owner, file, item: si, sub: 0, is_pub, krate, scope: module });
        self.item_defs.insert((file, si.0), d);
        Ok(Some(d))
    }

    /// Hot reload: the body blocks of `file`'s paired items that hold items but have no block
    /// module yet (a `use` or a fn added in a body) get one, under the block module or item
    /// module around them, as collect_body_items gives at load. Blocks already mapped keep theirs.
    fn collect_new_body_blocks(&mut self, file: u32, pairs: &[(u32, u32)]) -> Result<(), String> {
        let first = self.defs.len() as u32;
        let r = self.collect_new_body_blocks_in(file, pairs);
        let last = self.defs.len() as u32;
        self.body_added.extend((first..last).map(DefId));
        r
    }

    /// The defs commits gave items added inside bodies since the last call (collect_new_body_blocks).
    pub fn take_body_added(&mut self) -> Vec<DefId> {
        std::mem::take(&mut self.body_added)
    }

    fn collect_new_body_blocks_in(&mut self, file: u32, pairs: &[(u32, u32)]) -> Result<(), String> {
        for &(_, n) in pairs {
            let Some(&d) = self.item_defs.get(&(file, n)) else { continue };
            let def = self.def(d);
            if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn | DefKind::Const | DefKind::AssocConst | DefKind::Static) {
                continue;
            }
            let module = def.scope;
            let mut blocks = Vec::new();
            let ast = &self.files[file as usize].ast;
            item_blocks(ast, &ast.item(ItemId(n)).kind, &mut blocks);
            for b in blocks {
                self.collect_new_block_items(file, b, module, Some(d))?;
            }
        }
        Ok(())
    }

    fn collect_new_block_items(&mut self, file: u32, b: BlockId, module: u32, owner: Option<DefId>) -> Result<(), String> {
        let Some((items, subs)) = self.file_blocks[file as usize].get(&b.0).cloned() else { return Ok(()) };
        // A block module the commit carried over (its items paired) keeps its names only under
        // the module it was in. When the enclosing block's module is new (an item there was added
        // or removed), that block's names are new defs, and a lookup from this block falls through
        // to its old parent's: the old defs. Then this block gets a new module too (11-27: an
        // `if` block calling a nested fn returning `impl Trait` reached its old opaque).
        let carried = self.block_mods.get(&(file, b.0)).copied().filter(|&m| self.mods[m as usize].lexical_parent == Some(module));
        let inner = match carried {
            Some(m) => m,
            None if !items.is_empty() => {
                let krate = self.mods[module as usize].krate;
                let mdef = self.mods[module as usize].def;
                let inner = self.new_module(mdef, Some(module), Some(module), krate, file);
                self.block_mods.insert((file, b.0), inner);
                if let Some(o) = owner {
                    self.block_owner.insert(inner, o);
                }
                let (dir, mod_rs) = self.mod_dirs.get(&module).cloned().unwrap_or_else(|| (".".to_string(), true));
                self.collect_items(file, &items, inner, &dir, mod_rs)?;
                inner
            }
            None => module,
        };
        for sb in subs {
            self.collect_new_block_items(file, sb, inner, owner)?;
        }
        Ok(())
    }

    /// Items declared inside a fn/const body get anonymous block modules.
    fn collect_body_items(&mut self, file: u32, iid: ItemId, module: u32, owner: Option<DefId>) -> Result<(), String> {
        if self.file_pre_defs.get(&file).is_some_and(|pre| pre.no_block_items(iid)) { return Ok(()); }
        let mut blocks = Vec::new();
        let ast = &self.files[file as usize].ast;
        item_blocks(ast, &ast.item(iid).kind, &mut blocks);
        for b in blocks {
            self.collect_block_items(file, b, module, owner)?;
        }
        Ok(())
    }

    /// Items in a body block (and blocks below it), in the order rustc's walk meets them: each
    /// block holding items is an anonymous module. The blocks to visit come from the file's
    /// FilePrep (blocks without items anywhere below them are not listed).
    fn collect_block_items(&mut self, file: u32, b: BlockId, module: u32, owner: Option<DefId>) -> Result<(), String> {
        let Some((items, subs)) = self.file_blocks[file as usize].get(&b.0).cloned() else { return Ok(()) };
        let mut inner = module;
        if !items.is_empty() {
            let krate = self.mods[module as usize].krate;
            let mdef = self.mods[module as usize].def;
            inner = self.new_module(mdef, Some(module), Some(module), krate, file);
            self.block_mods.insert((file, b.0), inner);
            if let Some(o) = owner {
                self.block_owner.insert(inner, o);
            }
            let (dir, mod_rs) = self.mod_dirs.get(&module).cloned().unwrap_or_else(|| (".".to_string(), true));
            self.collect_items(file, &items, inner, &dir, mod_rs)?;
        }
        for sb in subs {
            self.collect_block_items(file, sb, inner, owner)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn flatten_use(&mut self, file: u32, module: u32, global: bool, t: &UseTree, prefix: &mut Vec<(SegKind, Sym)>, is_pub: bool, pos: u32) {
        match t {
            UseTree::Path(seg, rest) => {
                let s = self.ident(file, self.files[file as usize].ast.seg_name(*seg));
                prefix.push((self.files[file as usize].ast.seg_kind(*seg), s));
                let rest = *self.files[file as usize].ast.use_tree(*rest);
                self.flatten_use(file, module, global, &rest, prefix, is_pub, pos);
                prefix.pop();
            }
            UseTree::Name(seg, rename) => {
                let s = self.ident(file, self.files[file as usize].ast.seg_name(*seg));
                let mut segs = prefix.clone();
                // `use foo::{self}` imports `foo` itself
                let bind;
                let mut self_only = 0;
                if self.files[file as usize].ast.seg_kind(*seg) == SegKind::SelfValue && !segs.is_empty() {
                    self_only = BOUND_SELF_ONLY;
                    bind = match &rename.get() {
                        Some(r) => self.ident(file, *r),
                        None => segs[segs.len() - 1].1,
                    };
                } else {
                    segs.push((self.files[file as usize].ast.seg_kind(*seg), s));
                    bind = match &rename.get() {
                        Some(r) => self.ident(file, *r),
                        None => s,
                    };
                }
                self.imports.push(Import { module, global, segs, bind: Some(bind), glob: false, is_pub, done: false, file, pos, ext: false, bound: self_only });
            }
            UseTree::Glob => {
                self.imports.push(Import { module, global, segs: prefix.clone(), bind: None, glob: true, is_pub, done: false, file, pos, ext: false, bound: 0 });
            }
            UseTree::Group(v) => {
                // `use a::b::{};` imports nothing, but its prefix is resolved (and privacy-checked)
                if v.is_empty() && !prefix.is_empty() {
                    self.imports.push(Import { module, global, segs: prefix.clone(), bind: None, glob: true, is_pub: false, done: false, file, pos, ext: false, bound: BOUND_PREFIX_ONLY });
                }
                for x in self.files[file as usize].ast.list(*v).to_vec() {
                    self.flatten_use(file, module, global, &x, prefix, is_pub, pos);
                }
            }
        }
    }

    // ------------------------------------------------------------ imports

    /// Resolves all imports to a fixpoint. Unresolved imports are reported.
    pub fn resolve_imports(&mut self) {
        // A sparse collection can now have new edges on existing crates.
        // Their transitive visibility was computed against the old graph.
        for info in &mut self.crates { info.impl_view.take(); }
        self.resolve_imports_in(None);
    }

    fn invalidate_rsim_visible(&mut self, visible: Option<&[bool]>) {
        match visible {
            None => self.rsim_ext_cache.clear(),
            Some(v) => self.rsim_ext_cache.retain(|&m, _| !v.get(self.mods[m as usize].krate as usize).copied().unwrap_or(true)),
        }
    }

    fn resolve_imports_in(&mut self, visible: Option<&[bool]>) {
        crate::def_collector::flush_new_defs(self);
        self.invalidate_rsim_visible(visible);
        self.imports_done = false;
        self.glob_cache.clear(); self.glob_amb_cache.clear(); self.glob_prec_cache.clear();
        self.forget_bindings();
        self.resolve_imports_fixpoint(0);
        self.imports_done = true;
        crate::assoc::collect_in(self, visible);
        crate::def_collector::lower_legacy_const_generics_in(self, visible);
    }

    /// A synthetic wrapper file of `krate` added to `module` (its items
    /// collected there); returns its file index.
    pub fn add_generated_file(&mut self, path: &str, mut pf: ParsedFile, krate: u32, module: u32) -> Result<u32, String> {
        pf.bind_sources(path, &self.sources)?;
        let prep = prepare_file(&mut pf, &self.crates[krate as usize].cfg);
        for &(lo, hi) in &prep.idents {
            self.syms.intern_bytes(pf.bytes(lo, hi));
        }
        self.map_image(path, krate, &mut pf, false);
        self.files.push(std::sync::Arc::new(pf));
        self.note_file(self.files.len() - 1);
        self.file_paths.push(path.to_string());
        self.exec_profile_file(self.file_paths.len() as u32 - 1);
        self.file_crate.push(krate);
        self.file_blocks.push(prep.blocks);
        let f = self.files.len() as u32 - 1;
        let items: Vec<ItemId> = self.files[f as usize].ast.root_items.iter().copied().collect();
        self.collect_items(f, &items, module, "", false)?;
        crate::def_collector::flush_new_defs(self);
        Ok(f)
    }

    /// A crate added to a resolved program (a run-time module): only its imports (from `i0`)
    /// are resolved and reported. The program's own imports and the scope caches stay as they
    /// are -- no existing module can see the new crate.
    pub fn resolve_imports_from(&mut self, i0: usize) {
        let visible = self.crates_seeing_files(self.imports.iter().skip(i0).map(|i| i.file));
        self.resolve_imports_from_in(i0, &visible);
        crate::def_collector::lower_legacy_const_generics_in(self, Some(&visible));
    }

    /// Reload already lowers legacy owners after the import transaction.
    pub fn resolve_imports_from_in(&mut self, i0: usize, visible: &[bool]) {
        crate::def_collector::flush_new_defs(self);
        self.invalidate_rsim_visible(Some(visible));
        self.imports_done = false;
        self.resolve_imports_fixpoint(i0);
        self.imports_done = true;
        self.forget_bindings();
        crate::assoc::collect_in(self, Some(visible));
    }

    /// Append-only own-crate or restored-suffix load. Existing resolved links stay valid.
    pub fn resolve_imports_added(&mut self, i0: usize, first_def: usize) {
        crate::def_collector::flush_new_defs(self);
        self.imports_done = false;
        self.resolve_imports_fixpoint(i0);
        self.imports_done = true;
        let visible = self.crates_seeing_files(self.defs[first_def..].iter().map(|d| d.file));
        // a retained prefix's owners that lost their on-demand definitions are linked and lowered
        // again first, as the whole pass does them in definition order
        let relink = self.take_collected_relink();
        crate::assoc::collect_loaded_with(self, first_def, &visible, &relink.traits, &relink.impls);
        crate::def_collector::lower_legacy_const_generics_relinked(self, first_def, &visible, &relink.owners);
    }

    fn resolve_imports_fixpoint(&mut self, i0: usize) {
        self.resolve_imports_passes(i0);
        self.report_unresolved_imports(i0);
    }

    /// The import fixpoint's passes (no reporting).
    fn resolve_imports_passes(&mut self, i0: usize) {
        self.load_graph = None;
        if i0 == 0 {
            self.imports_of_module.clear();
        }
        for j in i0..self.imports.len() {
            let m = self.imports[j].module;
            self.imports_of_module.entry(m).or_default().push(j as u32);
        }
        let set: Vec<usize> = (i0..self.imports.len()).collect();
        let run = self.import_fixpoint(&set, &mut |p, i, _| {
            let ok = p.try_import(i);
            if ok { p.imports[i].done = true; }
            ok
        });
        if crate::preload::trace() {
            eprintln!("boot-trace: resolve: {} imports ({} glob); passes (resolved/tried): {}; {} tries waited on an open import, {} failures determined, {} forced", self.imports.len(), self.imports.iter().filter(|i| i.glob).count(), run.passes.join(", "), run.waited, run.failed, run.forced);
        }
    }

    /// One import fixpoint run over the open imports of `set` (ascending indices): strict passes
    /// while they make progress. A strict pass without progress is followed by a settle pass, which
    /// lifts the wait of an import found in one namespace (`open_binding_through_globs`). A settle
    /// pass without progress is a stall: the imports that failed in it without waiting stop making
    /// names wait (their failure is determined), and strict passes start again. A stall with no
    /// such import ends in a forced step: the lowest open import that resolves with the
    /// open-import wait (`import_waits`) lifted for it alone. That binding, and every one the run
    /// makes after it, is marked BOUND_SETTLED: rustc leaves such an import undetermined, and the
    /// import replay reports it. Then strict passes again; the run ends with a forced step that
    /// resolves nothing. A program with skipped files forces nothing: an import may wait on a
    /// file a later load brings (`defer_skipped_imports` defers it), and forcing would bind past
    /// what that file binds. `step(p, i, settle)` tries import i, marks it done when it resolves
    /// and does the caller's bookkeeping.
    fn import_fixpoint(&mut self, set: &[usize], step: &mut dyn FnMut(&mut Program, usize, bool) -> bool) -> FixRun {
        let tr = crate::preload::trace();
        let mut run = FixRun::default();
        let outer = IMPORT_RUN.with(|r| r.replace(ImportRun { active: true, block: true, current: usize::MAX, blocked: false }));
        RUN_TABLES.with(|t| {
            let mut run = RunTables::default();
            if !set.is_empty() && set.len() == self.imports.len() {
                run.modules.resize_with(self.mods.len(), || None);
            }
            *t.borrow_mut() = run;
        });
        self.import_failed.clear();
        let mut forced = false;
        let mut settle = false;
        // the imports of the last pass that failed without waiting on an open import
        let mut failing = Vec::new();
        // the open imports of `set`, in its order (a try only ever completes imports)
        let mut open: Vec<usize> = set.iter().copied().filter(|&i| !self.imports[i].done).collect();
        loop {
            self.import_settle = settle;
            let t0 = std::time::Instant::now();
            let (mut tried, mut ok) = (0, 0);
            failing.clear();
            for &i in &open {
                if self.imports[i].done {
                    continue;
                }
                tried += 1;
                if step(self, i, settle) {
                    if forced { self.imports[i].bound |= BOUND_SETTLED; }
                    RUN_TABLES.with(|t| t.borrow_mut().close(self, i));
                    ok += 1;
                } else if import_blocked() {
                    run.waited += 1;
                } else {
                    failing.push(i);
                }
            }
            if tr {
                run.passes.push(format!("{}/{} {:.1}ms{}", ok, tried, t0.elapsed().as_secs_f64() * 1e3, if settle { " (settle)" } else { "" }));
            }
            if ok > 0 {
                open.retain(|&i| !self.imports[i].done);
                settle = false;
                continue;
            }
            if !settle {
                settle = true;
                continue;
            }
            // a stall: an import that failed without waiting fails whatever the others bind (rustc:
            // its failure is determined) and makes nothing wait any more -- under a lazy load only
            // one the deferral would not defer (a later file may still bring what it looks for)
            let deferred = if self.skipped_files.is_empty() || failing.is_empty() {
                crate::fxhash::HashSet::default()
            } else {
                let pending: Vec<usize> = (0..self.imports.len()).filter(|&i| !self.imports[i].done).collect();
                self.deferred_by_stops(&self.deferral_stops(&pending))
            };
            let failed = failing.iter().filter(|&&i| !deferred.contains(&i) && self.import_failed.insert(i as u32)).count();
            if failed > 0 {
                run.failed += failed;
                settle = false;
                continue;
            }
            if !self.skipped_files.is_empty() {
                break;
            }
            // the forced step: the lowest open import that resolves without the wait
            let t0 = std::time::Instant::now();
            let mut got = None;
            for &i in &open {
                if self.imports[i].done {
                    continue;
                }
                IMPORT_RUN.with(|r| r.set(ImportRun { block: false, ..r.get() }));
                let ok = step(self, i, true);
                IMPORT_RUN.with(|r| r.set(ImportRun { block: true, ..r.get() }));
                if ok {
                    got = Some(i);
                    break;
                }
            }
            let Some(i) = got else { break };
            self.imports[i].bound |= BOUND_SETTLED;
            RUN_TABLES.with(|t| t.borrow_mut().close(self, i));
            forced = true;
            run.forced += 1;
            if tr {
                run.passes.push(format!("1 forced {:.1}ms", t0.elapsed().as_secs_f64() * 1e3));
            }
            settle = false;
        }
        self.import_settle = false;
        run.waited_on = RUN_TABLES.with(|t| t.take().waited_on);
        IMPORT_RUN.with(|r| r.set(outer));
        run
    }

    /// Whether this thread's import fixpoint run makes `name` in module `m` wait (`m`'s own table
    /// missed it): an import of `m` other than the one being resolved is still open, binds that
    /// name in this namespace and is visible from the module of the one being resolved, so what
    /// `m`'s globs or the scopes outside it give now may be shadowed (rustc ident.rs: undetermined
    /// while such a single import may still define the name; one the lookup cannot see -- itself, or
    /// behind a glob on the way to `m` (`via`) -- or whose failure is determined, is skipped). Marks
    /// the try blocked.
    fn import_waits(&self, m: u32, name: Sym, ns_type: bool, via: &[u32]) -> bool {
        let r = IMPORT_RUN.with(|r| r.get());
        if !r.block {
            return false;
        }
        let bit = if ns_type { BOUND_TYPES } else { BOUND_VALUES };
        // (no list without an open import binding the name; the visibility filter keeps it)
        let mut waits: Vec<u32> = RUN_TABLES.with(|t| {
            let mut t = t.borrow_mut();
            let open = t.open(self, m);
            open.names.get(&name).map_or(Vec::new(), |v| v.iter().copied().filter(|&j| {
                let im = &self.imports[j as usize];
                j as usize != r.current && !im.done && im.bound & bit == 0 && (ns_type || im.bound & BOUND_SELF_ONLY == 0)
                    && !self.import_failed.contains(&j)
            }).collect())
        });
        if waits.is_empty() {
            return false;
        }
        let from = self.imports.get(r.current).map(|im| im.module);
        if let Some(from) = from {
            if !self.globs_visible(via, m, from) {
                return false;
            }
            waits.retain(|&j| self.vis_visible(self.open_import_vis(j), from));
        }
        if waits.is_empty() {
            return false;
        }
        RUN_TABLES.with(|t| t.borrow_mut().waited_on.extend(waits));
        IMPORT_RUN.with(|c| c.set(ImportRun { blocked: true, ..r }));
        true
    }

    /// Whether module `from` sees what module `m` binds through the globs a lookup followed to it
    /// (`via`: the modules whose globs it walks, outermost first): every glob on the way is `pub` or
    /// one of a module `from` is inside.
    fn globs_visible(&self, via: &[u32], m: u32, from: u32) -> bool {
        via.iter().zip(via.iter().skip(1).chain(std::iter::once(&m))).all(|(&p, &x)| {
            let pm = &self.mods[p as usize];
            pm.globs().iter().any(|&(g, gv)| {
                let d = self.def(g);
                d.kind == DefKind::Mod && d.sub == x && self.vis_visible(gv, from)
            })
        })
    }

    /// The visibility of open import `j` for `import_waits`: a private one is its module's, a `pub`
    /// one its item's (`import_vis`, kept for the run once it cannot change; a `pub(in path)`
    /// resolves its path, which waits on nothing).
    fn open_import_vis(&self, j: u32) -> BindVis {
        let im = &self.imports[j as usize];
        if !im.is_pub {
            return Some(self.mods[im.module as usize].normal);
        }
        if let Some(v) = RUN_TABLES.with(|t| t.borrow().vis.get(&j).copied()) {
            return v;
        }
        let r = IMPORT_RUN.with(|r| r.replace(ImportRun { block: false, ..r.get() }));
        let seen = provisional_vis();
        let v = self.import_vis(im);
        IMPORT_RUN.with(|c| c.set(r));
        if provisional_vis() == seen { RUN_TABLES.with(|t| t.borrow_mut().vis.insert(j, v)); }
        v
    }

    /// The visibility of the `use` (or `extern crate`) item an import came from; private where the
    /// item is not found.
    pub fn import_vis(&self, im: &Import) -> BindVis {
        let Some(f) = self.files.get(im.file as usize) else { return Some(self.mods[im.module as usize].normal) };
        let at_pos = || f.ast.items.iter().filter(|it| it.lo == im.pos && matches!(it.kind, ItemKind::Use { .. } | ItemKind::ExternCrate(_)));
        let item = at_pos().find(|it| !it.vis().is_private() == im.is_pub).or_else(|| at_pos().next());
        match item {
            Some(it) => self.vis_module(im.file, im.module, &it.vis()),
            None => Some(self.mods[im.module as usize].normal),
        }
    }

    /// A module declared by a reached file whose own file the Rust selection skipped.
    fn skipped_module(&self, m: u32) -> bool {
        let module = &self.mods[m as usize];
        if module.parent_mod.is_none() || module.lexical_parent.is_some() { return false; }
        let d = self.def(module.def);
        d.kind == DefKind::Mod && module.file == d.file
            && matches!(self.files[d.file as usize].ast.item(d.item).kind, ItemKind::Mod(Opt::None))
    }

    /// The module an unresolved import's lookup stopped in: its deepest
    /// resolvable module prefix (the importing module for a first segment).
    fn import_stop(&self, i: usize) -> u32 {
        let im = &self.imports[i];
        let edition = self.crates[self.mods[im.module as usize].krate as usize].edition;
        let full = if im.glob { im.segs.len() } else { im.segs.len().saturating_sub(1) };
        // (a prefix through a name an open import may still bind stops before it, as the
        // import's own resolution does: `import_waits`)
        let outer = IMPORT_RUN.with(|r| r.replace(ImportRun { active: true, block: true, current: i, blocked: false }));
        // (outside a run the tables are those of an earlier run, perhaps another program's)
        if !outer.active {
            RUN_TABLES.with(|t| *t.borrow_mut() = RunTables::default());
        }
        // (what this lookup waits on is no wait of the run's tries: FixRun::waited_on)
        let waited_on = RUN_TABLES.with(|t| std::mem::take(&mut t.borrow_mut().waited_on));
        let mut stop = im.module;
        for k in (1..=full).rev() {
            IMPORT_RUN.with(|r| r.set(ImportRun { blocked: false, ..r.get() }));
            if let Some(d) = self.resolve_mod_path(im.module, im.global, &im.segs[..k], edition < 2018, true) {
                if import_blocked() {
                    continue;
                }
                let def = self.def(d);
                stop = if def.kind == DefKind::Mod { def.sub } else { u32::MAX };
                break;
            }
        }
        RUN_TABLES.with(|t| t.borrow_mut().waited_on = waited_on);
        IMPORT_RUN.with(|r| r.set(outer));
        stop
    }

    /// Rust file selection skips modules no reached item looks into. An import
    /// stopping in such a module (or in one whose scope depends on another
    /// deferred import or glob) may still lack a binding; it is not an error.
    fn defer_skipped_imports(&mut self, i0: usize, pending: &[usize]) -> crate::fxhash::HashSet<usize> {
        let mut deferred = crate::fxhash::HashSet::default();
        if i0 == 0 { self.deferred_imports.clear(); }
        // a restored collected program has no plan but may still have skipped modules
        if !self.session.options.rs_lazy || (self.demand_plan.is_none() && self.skipped_files.is_empty()) { return deferred; }
        if !(0..self.mods.len() as u32).any(|m| self.skipped_module(m)) { self.deferred_waits.clear(); self.deferred_binds.clear(); return deferred; }
        let stops = self.deferral_stops(pending);
        deferred = self.deferred_by_stops(&stops);
        for &i in &deferred {
            self.imports[i].done = false;
            self.deferred_imports.push((self.imports[i].module, if self.imports[i].glob { None } else { self.imports[i].bind }));
        }
        self.compute_deferred_waits(&stops, &deferred);
        if i0 == 0 { self.load_graph = Some(self.load_graph_from_stops(stops)); }
        deferred
    }

    /// The imports a deferral looks at, with their stops: `pending`, and the imports settled in one
    /// namespace only. Settling can finish an import in only one namespace. Its other binding may
    /// still depend on a skipped file (for example a value found through a glob, while the
    /// explicitly re-exported type is deferred). Keep that chain in the miss graph too: rustc
    /// resolves a use independently in each namespace.
    fn deferral_stops(&self, pending: &[usize]) -> Vec<(usize, u32)> {
        let partial = self.imports.iter().enumerate().filter_map(|(i, im)| {
            let m = &self.mods[im.module as usize];
            (im.done && !im.glob && im.bind.is_some_and(|b| self.syms.str(b) != "_"
                && (!m.types.contains_key(&b) || !m.values.contains_key(&b)))).then_some(i)
        });
        pending.iter().copied().chain(partial).map(|i| (i, self.import_stop(i))).collect()
    }

    /// The imports of `stops` a lazy load defers: those that stop in an incomplete module -- a
    /// skipped one, one with a glob of an incomplete one, the module of a deferred import.
    fn deferred_by_stops(&self, stops: &[(usize, u32)]) -> crate::fxhash::HashSet<usize> {
        let mut deferred = crate::fxhash::HashSet::default();
        let mut incomplete: crate::fxhash::HashSet<u32> = (0..self.mods.len() as u32).filter(|&m| self.skipped_module(m)).collect();
        if incomplete.is_empty() { return deferred; }
        loop {
            let mut changed = false;
            for m in 0..self.mods.len() as u32 {
                if !incomplete.contains(&m) && self.mods[m as usize].globs().iter()
                    .any(|(t, _)| self.def(*t).kind == DefKind::Mod && incomplete.contains(&self.def(*t).sub)) {
                    incomplete.insert(m);
                    changed = true;
                }
            }
            for &(i, stop) in stops {
                if deferred.contains(&i) || !incomplete.contains(&stop) { continue; }
                deferred.insert(i);
                changed |= incomplete.insert(self.imports[i].module);
            }
            if !changed { break; }
        }
        deferred
    }

    /// Which skipped modules each incomplete module waits on: a skipped module itself, an
    /// importer through its deferred imports' stops, a glob importer through its targets.
    fn compute_deferred_waits(&mut self, stops: &[(usize, u32)], deferred: &crate::fxhash::HashSet<usize>) {
        let mut waits: HashMap<u32, std::collections::BTreeSet<u32>> = HashMap::default();
        for &m in self.skipped_files.keys() { waits.entry(m).or_default().insert(m); }
        loop {
            let mut changed = false;
            for &(i, stop) in stops {
                if !deferred.contains(&i) { continue; }
                let Some(from) = waits.get(&stop).cloned() else { continue };
                let w = waits.entry(self.imports[i].module).or_default();
                let n = w.len();
                w.extend(from);
                changed |= w.len() != n;
            }
            for m in 0..self.mods.len() as u32 {
                let targets: Vec<u32> = self.mods[m as usize].globs().iter()
                    .filter(|(t, _)| self.def(*t).kind == DefKind::Mod).map(|(t, _)| self.def(*t).sub).collect();
                for t in targets {
                    let Some(from) = waits.get(&t).cloned() else { continue };
                    let w = waits.entry(m).or_default();
                    let n = w.len();
                    w.extend(from);
                    changed |= w.len() != n;
                }
            }
            if !changed { break; }
        }
        let mut binds: HashMap<(u32, Sym), Vec<u32>> = HashMap::default();
        for &(i, stop) in stops {
            let im = &self.imports[i];
            let (Some(bind), false) = (im.bind, im.glob) else { continue };
            if !deferred.contains(&i) { continue; }
            if let Some(w) = waits.get(&stop) { binds.entry((im.module, bind)).or_default().extend(w.iter().copied()); }
        }
        self.deferred_binds = binds;
        self.deferred_waits = waits.into_iter().map(|(m, w)| (m, w.into_iter().collect())).collect();
    }

    /// Module `m` waits on skipped module `skipped`: a name its globs miss is noted for that one.
    #[cfg(test)]
    pub(crate) fn wait_for_skipped(&mut self, m: u32, skipped: u32) { self.deferred_waits.insert(m, vec![skipped]); }

    pub fn warm_skipped_indexes(&self) {
        for (m, (path, ..)) in &self.skipped_files {
            let c = &self.crates[self.mods[*m as usize].krate as usize];
            if let Ok(s) = c.context.read_source(path) { let _ = c.context.rust_outline(path, &s.src, c.edition, &c.cfg); }
        }
    }

    /// The skipped module whose file is `path`, if any (a file of a module the file selection
    /// deferred, which nothing has loaded).
    pub fn skipped_module_of(&self, path: &str) -> Option<u32> {
        let want = crate::vfs::normalize_path(path);
        self.skipped_files.iter().find(|(_, (p, ..))| crate::vfs::normalize_path(p) == want).map(|(m, _)| *m)
    }

    /// A save of `path`, the file of a skipped module: its crate reads the saved text from now
    /// on, so the module's outline and its first load see the save, not the text the boot read.
    /// False when no skipped module has `path`. (The caller holds the front's write lock.)
    pub fn save_skipped_source(&mut self, path: &str, src: std::sync::Arc<[u8]>) -> bool {
        let Some(m) = self.skipped_module_of(path) else { return false };
        let own = self.skipped_files[&m].0.clone();
        let krate = self.mods[m as usize].krate;
        let c = &mut self.crates[krate as usize];
        c.context = c.context.edited(&own, src.clone());
        // (and the contexts a refused edit of another file of the crate goes back to: the
        // skipped file has no versions of its own)
        for (f, context) in self.source_versions.iter_mut() {
            if self.file_crate.get(*f as usize) == Some(&krate) {
                *context = context.edited(&own, src.clone());
            }
        }
        true
    }

    /// Whether the file of skipped module `m` may bind `name` for a lookup from outside it:
    /// an item, macro, child module or public import of that name, or a public glob import
    /// (unknown names). From the file's outline index (no parse); no index: true.
    pub fn skipped_declares(&self, m: u32, name: &str) -> bool {
        let Some((path, ..)) = self.skipped_files.get(&m) else { return false };
        // "": a deferred import of the missed name stopped in this module
        if name.is_empty() { return true; }
        let c = &self.crates[self.mods[m as usize].krate as usize];
        let index = {
            c.context.read_source(path).ok().and_then(|s| c.context.rust_outline(path, &s.src, c.edition, &c.cfg)).map(|o| std::sync::Arc::new(o.index.clone()))
        };
        let Some(ix) = index else { return true };
        let public = |v: &crate::rs_index::Vis| !matches!(v, crate::rs_index::Vis::Private);
        ix.items.iter().any(|i| i.name == name) || ix.macros.iter().any(|i| i.name == name)
            || ix.modules.iter().any(|i| i.name == name)
            || ix.uses.iter().any(|u| public(&u.vis) && (u.glob || u.alias.as_deref().unwrap_or_else(|| u.path.rsplit("::").next().unwrap_or("")) == name))
    }

    /// The skipped modules worth loading for `misses`: still skipped, and their outline can bind
    /// the missed name.
    pub fn misses_to_load(&self, misses: &[(u32, String)]) -> Vec<u32> {
        let mut mods = Vec::new();
        let trace = std::env::var_os("RELAX_DEFERRED_TRACE").is_some();
        for (m, name) in misses {
            let skipped = self.skipped_files.contains_key(m);
            let declares = skipped && self.skipped_declares(*m, name);
            if trace {
                eprintln!("relax deferred: miss `{}` in {} ({})", name, self.def_path(self.mods[*m as usize].def),
                    if !skipped { "not skipped" } else if declares { "load" } else { "outline does not bind it" });
            }
            if !mods.contains(m) && declares { mods.push(*m); }
        }
        mods
    }

    /// Unresolved or single-namespace imports participate in the miss graph. A
    /// settled import can still acquire its other namespace after a skipped load.
    fn import_may_wait(&self, i: usize) -> bool {
        let im = &self.imports[i];
        !im.done
            || (!im.glob
                && im.bind.is_some_and(|b| {
                    self.syms.str(b) != "_"
                        && (!self.mods[im.module as usize].types.contains_key(&b) || !self.mods[im.module as usize].values.contains_key(&b))
                }))
    }

    fn index_load_modules(&self, graph: &mut LoadGraph) {
        for m in graph.modules..self.mods.len() {
            let md = &self.mods[m];
            if let Some(p) = md.lexical_parent {
                graph.lexical.entry(p).or_default().push(m as u32);
            }
            for &(g, _) in md.globs() {
                let d = self.def(g);
                if d.kind == DefKind::Mod {
                    graph.globs.entry(d.sub).or_default().insert(m as u32);
                }
            }
        }
        graph.modules = self.mods.len();
    }

    fn make_load_graph(&self) -> LoadGraph {
        self.load_graph_from_stops((0..self.imports.len()).filter(|&i| self.import_may_wait(i)).map(|i| (i, self.import_stop(i))))
    }

    fn load_graph_from_stops(&self, stops: impl IntoIterator<Item = (usize, u32)>) -> LoadGraph {
        let mut graph = LoadGraph::default();
        self.index_load_modules(&mut graph);
        for (i, stop) in stops {
            graph.stop(i, Some(stop));
        }
        for (&m, waits) in &self.deferred_waits {
            for &s in waits {
                graph.waiters.entry(s).or_default().insert(m);
            }
        }
        graph
    }

    /// Follow binding changes through globs and imports that stopped at them. The
    /// source-ordered set preserves the full resolver's publication/pass order.
    fn load_import_cone(
        &self,
        graph: &LoadGraph,
        seeds: impl IntoIterator<Item = u32>,
        modules: &mut crate::fxhash::HashSet<u32>,
        imports: &mut std::collections::BTreeSet<usize>,
    ) {
        let mut todo: Vec<_> = seeds.into_iter().collect();
        while let Some(m) = todo.pop() {
            if !modules.insert(m) {
                continue;
            }
            if let Some(v) = graph.globs.get(&m) {
                todo.extend(v);
            }
            if let Some(v) = graph.lexical.get(&m) {
                todo.extend(v);
            }
            if let Some(v) = self.imports_of_module.get(&m) {
                imports.extend(v.iter().map(|&i| i as usize).filter(|&i| self.import_may_wait(i)));
            }
            if let Some(v) = graph.at_stop.get(&m) {
                for &i in v {
                    imports.insert(i);
                    todo.push(self.imports[i].module);
                }
            }
        }
    }

    /// Recompute the affected wait subgraph from empty sets, retaining unaffected
    /// boundary values. Starting empty removes the loaded stop even inside cycles.
    fn update_load_waits(
        &mut self,
        graph: &mut LoadGraph,
        modules: &crate::fxhash::HashSet<u32>,
        imports: &std::collections::BTreeSet<usize>,
    ) {
        for &m in modules {
            if let Some(old) = self.deferred_waits.remove(&m) {
                for s in old {
                    if let Some(v) = graph.waiters.get_mut(&s) {
                        v.remove(&m);
                    }
                }
            }
            if self.skipped_files.contains_key(&m) {
                self.deferred_waits.insert(m, vec![m]);
            }
        }
        let mut ordered: Vec<_> = modules.iter().copied().collect();
        ordered.sort_unstable();
        loop {
            let mut changed = false;
            for &m in &ordered {
                let mut waits = std::collections::BTreeSet::new();
                if self.skipped_files.contains_key(&m) {
                    waits.insert(m);
                }
                for &(g, _) in self.mods[m as usize].globs() {
                    let d = self.def(g);
                    if d.kind == DefKind::Mod {
                        if let Some(w) = self.deferred_waits.get(&d.sub) {
                            waits.extend(w);
                        }
                    }
                }
                if let Some(v) = self.imports_of_module.get(&m) {
                    for &i in v {
                        if let Some(stop) = graph.stops.get(&(i as usize)) {
                            if let Some(w) = self.deferred_waits.get(stop) {
                                waits.extend(w);
                            }
                        }
                    }
                }
                let waits: Vec<u32> = waits.into_iter().collect();
                if self.deferred_waits.get(&m).map_or(!waits.is_empty(), |old| *old != waits) {
                    self.deferred_waits.insert(m, waits);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for &m in modules {
            if let Some(w) = self.deferred_waits.get(&m) {
                for &s in w {
                    graph.waiters.entry(s).or_default().insert(m);
                }
            }
            if let Some(v) = self.imports_of_module.get(&m) {
                for &i in v {
                    if let Some(b) = self.imports[i as usize].bind {
                        self.deferred_binds.remove(&(m, b));
                    }
                }
            }
        }
        self.deferred_imports.retain(|(m, _)| !modules.contains(m));
        for &i in imports {
            let Some(stop) = graph.stops.get(&i) else { continue };
            let Some(w) = self.deferred_waits.get(stop).filter(|w| !w.is_empty()) else { continue };
            let im = &mut self.imports[i];
            im.done = false;
            self.deferred_imports.push((im.module, if im.glob { None } else { im.bind }));
            if let (Some(b), false) = (im.bind, im.glob) {
                self.deferred_binds.entry((im.module, b)).or_default().extend(w);
            }
        }
    }

    /// Loads a skipped file and resolves only its import dependency cone. Caller
    /// holds the unit/front write locks; no reader runs while bindings change.
    pub fn load_deferred_module(&mut self, m: u32) -> Result<usize, String> {
        self.load_deferred_module_changes(m).map(|(first, _)| first)
    }

    /// Also reports whether collection/import resolution changed the declaration
    /// surface, avoiding a whole-program binding census in the JIT's loader.
    pub fn load_deferred_module_changes(&mut self, m: u32) -> Result<(usize, bool), String> {
        if !self.skipped_files.contains_key(&m) {
            return Ok((self.defs.len(), false));
        }
        self.imports_done = false;
        let indexed = self.load_graph.is_none();
        let mut graph = self.load_graph.take().unwrap_or_else(|| self.make_load_graph());
        self.index_load_modules(&mut graph);
        let t_load = std::time::Instant::now();
        let (path, cdir, is_mod_rs) = self.skipped_files.remove(&m).unwrap();
        let (d0, i0, m0) = (self.defs.len(), self.imports.len(), self.mods.len());
        let krate = self.mods[m as usize].krate;
        let edition = self.crates[krate as usize].edition;
        self.cur_mod_path = self.def_path(self.mods[m as usize].def);
        let f = self.load_file(&path, edition, krate)?;
        self.set_mod_file(m, f);
        let items = self.files[f as usize].ast.root_items.clone();
        let collected = self.collect_items(f, &items, m, &cdir, is_mod_rs);
        self.file_pre_defs.remove(&f);
        crate::def_collector::flush_new_defs(self);
        collected?;
        self.index_load_modules(&mut graph);
        for i in i0..self.imports.len() {
            self.imports_of_module.entry(self.imports[i].module).or_default().push(i as u32);
            graph.stop(i, Some(self.import_stop(i)));
        }
        let mut seeds = vec![m];
        seeds.extend(m0 as u32..self.mods.len() as u32);
        if let Some(v) = graph.waiters.get(&m) {
            seeds.extend(v);
        }
        let mut affected = crate::fxhash::HashSet::default();
        let mut imports = std::collections::BTreeSet::new();
        self.load_import_cone(&graph, seeds, &mut affected, &mut imports);
        let mut changed = crate::fxhash::HashSet::default();
        changed.insert(m);
        changed.extend(m0 as u32..self.mods.len() as u32);
        let (mut retried, mut settled, mut completed) = (0usize, 0usize, 0usize);
        let mut bindings_changed = self.defs.len() != d0 || self.imports.len() != i0;
        let mut done_before: Vec<_> = imports.iter().map(|&i| (i, self.imports[i].done)).collect();
        // The cone already follows every possible completion through its
        // importers. New glob edges end in modules in that cone, so they
        // cannot add an outside consumer during these append-only passes.
        let mut cone: Vec<usize> = imports.iter().copied().collect();
        let cone0 = cone.len();
        let mut step = |p: &mut Program, i: usize, settle: bool| -> bool {
            retried += 1;
            settled += usize::from(settle);
            let module = p.imports[i].module;
            let md = &p.mods[module as usize];
            let before = (md.types.len(), md.values.len(), md.globs().len(), md.anon_traits().len());
            let ok = p.try_import(i);
            if ok {
                p.imports[i].done = true;
                completed += 1;
            }
            let md = &p.mods[module as usize];
            let after = (md.types.len(), md.values.len(), md.globs().len(), md.anon_traits().len());
            if before != after || ok {
                bindings_changed |= before != after;
                changed.insert(module);
                if before.2 != after.2 {
                    // try_import inserts in source order, possibly before an
                    // already-resolved glob. The new edge is not always last.
                    for &(g, _) in md.globs() {
                        let d = p.def(g);
                        if d.kind == DefKind::Mod {
                            graph.globs.entry(d.sub).or_default().insert(module);
                        }
                    }
                }
            }
            ok
        };
        // ... and the open imports outside it that its lookups waited on (`import_waits`), until
        // none is new: a failure is determined only in a run that tries the failing import
        // (`import_failed` is the run's). Without them an import of the cone waited for good on
        // one that never completes -- `use dep::sync::Mutex` beside `use dep::dep;`, a re-export
        // of a proc macro that binds no type or value -- unless the load was the last of the
        // program's skipped modules (the fixpoint forces a wait only then).
        loop {
            let run = self.import_fixpoint(&cone, &mut step);
            let more: Vec<usize> = run.waited_on.into_iter().map(|j| j as usize).filter(|&j| !self.imports[j].done && imports.insert(j)).collect();
            if more.is_empty() {
                break;
            }
            done_before.extend(more.iter().map(|&j| (j, false)));
            cone = imports.iter().copied().collect();
        }
        for &i in &imports {
            graph.stop(i, self.import_may_wait(i).then(|| self.import_stop(i)));
        }
        self.update_load_waits(&mut graph, &affected, &imports);
        bindings_changed |= done_before.iter().any(|&(i, done)| self.imports[i].done != done);
        let invalid = graph.glob_closure(changed);
        self.rsim_ext_cache.retain(|m, _| !invalid.contains(m));
        // Scope/trait-scope also read the implicit prelude. A changed prelude
        // therefore invalidates those scopes even without an explicit glob edge.
        let prelude_changed = self.prelude_modules().iter().any(|m| invalid.contains(m));
        let scope = retain_load_memos(&mut self.scope_cache, |(m, _, _), v| !prelude_changed && !invalid.contains(m) && v.0.is_some());
        // (a name missed in `m` may be there now, and give a binding on the way another visibility)
        let glob = retain_load_memos(&mut self.glob_cache, |(x, _, _), v| !invalid.contains(x) && v.0.is_some()
            && v.2.as_ref().is_none_or(|n| n.iter().all(|x| x.0 != m)));
        let trait_bind = retain_load_memos(&mut self.trait_bind_cache, |m, v| !invalid.contains(m) && !v.is_empty());
        let trait_scope = retain_load_memos(&mut self.trait_scope, |m, v| !prelude_changed && !invalid.contains(m) && !v.is_empty());
        self.imports_done = true;
        self.load_graph = Some(graph);
        if std::env::var_os("RELAX_DEFERRED_TRACE").is_some() {
            let kept = scope.0 + glob.0 + trait_bind.0 + trait_scope.0;
            let dropped = scope.1 + glob.1 + trait_bind.1 + trait_scope.1;
            eprintln!("relax deferred: front-load {} cone={}+{} waited on imports_retried={} imports_done={} settle_retries={} wait_modules={} modules_invalidated={} cache_kept={} cache_dropped={} prelude_changed={} scope={:?} glob={:?} trait_bind={:?} trait_scope={:?} index_built={} in {:.2} ms",
                self.def_path(self.mods[m as usize].def), cone0, cone.len() - cone0, retried, completed, settled, affected.len(),
                if prelude_changed { self.mods.len() } else { invalid.len() }, kept, dropped, prelude_changed,
                scope, glob, trait_bind, trait_scope, indexed, t_load.elapsed().as_secs_f64() * 1e3);
        }
        Ok((d0, bindings_changed))
    }

    /// After a batch of load_deferred_module calls: the crates that see the new files get
    /// what resolve_imports gives a loaded program -- trait-item links and synthesized RPITIT
    /// items and legacy const generic owners -- for what the batch can change: the definitions
    /// it added (assoc::collect_loaded, def_collector::lower_legacy_const_generics_added), as a
    /// declaration edit's reload scopes them (lead decision 52 R1). Without the links an impl
    /// item of a loaded module never answers its trait's projection (`<T as Deref>::Target` was
    /// {error}). `first_def`: the first definition the batch added.
    pub fn link_deferred_modules(&mut self, first_file: u32, first_def: usize) {
        if first_file as usize >= self.files.len() { return; }
        let visible = self.crates_seeing_files(first_file..self.files.len() as u32);
        crate::assoc::collect_loaded(self, first_def, &visible);
        crate::def_collector::lower_legacy_const_generics_added(self, first_def, &visible);
    }

    /// Unresolved imports (from `i0`) become errors.
    /// An unresolved import that still binds nothing reportable: a name bound in
    /// the other namespace, or a macro name (macros resolve by name at the call).
    fn import_reportable(&self, i: usize, macro_binds: &mut Option<crate::fxhash::HashSet<Sym>>) -> bool {
        let im = &self.imports[i];
        // bound in one namespace while waiting for the other: resolved
        if im.bound & (BOUND_TYPES | BOUND_VALUES) != 0 {
            return false;
        }
        // `use std::eprintln;` / `use alloc::format;`: built-in macros need no import
        if !im.glob {
            if let Some((_, last)) = im.segs.last() {
                // a macro is named by the module that holds it: `use m::assert;` of a module of
                // this crate that has no such macro (only `std`'s root and the crate root have
                // macros by name) is unresolved however the name is known elsewhere
                if im.segs.len() > 1 {
                    let krate = self.mods[im.module as usize].krate;
                    let edition = self.crates[krate as usize].edition;
                    if let Some(parent) = self.resolve_mod_path(im.module, im.global, &im.segs[..im.segs.len() - 1], edition < 2018, true) {
                        let pd = self.def(parent);
                        if pd.kind == DefKind::Mod && pd.krate == krate && self.crates[krate as usize].root_mod != pd.sub
                            && !self.mods[pd.sub as usize].macros().contains_key(last)
                            && !macro_binds.get_or_insert_with(|| self.macro_import_binds()).contains(last) {
                            return true;
                        }
                    }
                }
                if BUILTIN_MACROS.contains(&self.syms.str(*last)) {
                    return false;
                }
                // derives / proc macros of the graph's proc-macro crates (pmhost) and
                // Relax's built-in macros live outside the type/value namespaces
                if crate::macro_reg::has_macro(self.syms.str(*last)) || crate::builtins::is_macro_name(self.syms.str(*last)) {
                    return false;
                }
                // `use dep::some_macro;` of a `#[macro_export]` macro_rules! (macros resolve
                // by name at the call; this import names nothing in the other namespaces)
                // `pub use some_macro;` of a crate-local macro_rules! (2018 path-based
                // macro re-export within the crate)
                let kname = self.syms.str(self.crates[self.mods[im.module as usize].krate as usize].name);
                if self.macros.defs.get(self.syms.str(*last)).map_or(false, |v| v.iter().any(|d| d.exported || d.krate == kname)) {
                    return false;
                }
                // `use m::alias as other;` of a name another import binds to a macro
                // (derive output: `pub use __gen as ancestry;` .. `use x::ancestry as b;`)
                if macro_binds.get_or_insert_with(|| self.macro_import_binds()).contains(last) {
                    return false;
                }
            }
        }
        true
    }

    /// The imports from `i0` that are still open and name something an unresolved import is an
    /// error for (import_reportable: not a macro, not bound in the other namespace).
    pub fn open_reportable_imports(&self, i0: usize) -> Vec<usize> {
        let mut macro_binds: Option<crate::fxhash::HashSet<Sym>> = None;
        (i0..self.imports.len()).filter(|&i| !self.imports[i].done && self.import_reportable(i, &mut macro_binds)).collect()
    }

    /// `open_reportable_imports` among the imports `ids` (by index) alone: one crate's.
    pub fn open_reportable_among(&self, ids: &[usize]) -> Vec<usize> {
        let mut macro_binds: Option<crate::fxhash::HashSet<Sym>> = None;
        ids.iter().copied().filter(|&i| !self.imports[i].done && self.import_reportable(i, &mut macro_binds)).collect()
    }

    /// Unresolved imports (from `i0`) become errors.
    fn report_unresolved_imports(&mut self, i0: usize) {
        let mut macro_binds: Option<crate::fxhash::HashSet<Sym>> = None;
        let pending: Vec<usize> = (i0..self.imports.len()).filter(|&i| !self.imports[i].done).collect();
        let deferred = self.defer_skipped_imports(i0, &pending);
        let reportable: Vec<usize> = pending.into_iter().filter(|&i| self.import_reportable(i, &mut macro_binds)).collect();
        for i in reportable {
            if !deferred.contains(&i) {
                let p = self.import_path(i);
                let im = &self.imports[i];
                let f = &self.files[im.file as usize];
                let source_pos = f.diagnostic_pos(im.pos);
                let source_pos = source_pos.min(f.src_len);
                let end = f.src[source_pos as usize..f.src_len as usize].iter().position(|c| *c == b';').map_or(source_pos, |n| source_pos + n as u32);
                let name = p.rsplit("::").next().unwrap_or(&p);
                let pos = if f.token_input {
                    f.toks.iter().skip_while(|t| t.lo < im.pos).take_while(|t| t.kind != crate::lexer::T::Semi)
                        .filter(|t| f.bytes(t.lo, t.hi) == name.as_bytes()).last().map_or(im.pos, |t| t.lo)
                } else {
                    std::str::from_utf8(&f.src[source_pos as usize..end as usize]).ok().and_then(|s| s.rfind(name)).map_or(source_pos, |n|source_pos+n as u32)
                };
                let mut d = self.diagnostic(im.file, pos, "resolve", format!("E0432: unresolved import `{}`", p));
                let location = self.source_location(im.file, pos);
                self.suggest(&mut d, &location, im.module);
                // (where rustc puts it: the segment that does not resolve, with rustc's code -- a
                // line without a code is a makepad run bug to the check, check.rs is_internal)
                let (line, col) = location.source.line_col(location.span.lo);
                let human = format!("{}:{}:{}: E0432: unresolved import `{}`", location.source.path(), line, col, p);
                self.errors.push(crate::diag::record(human,d));
            }
        }
    }

    fn try_import(&mut self, i: usize) -> bool {
        IMPORT_RUN.with(|r| r.set(ImportRun { current: i, blocked: false, ..r.get() }));
        let module = self.imports[i].module;
        let global = self.imports[i].global;
        let glob = self.imports[i].glob;
        let segs = &self.imports[i].segs;
        let qualified = segs.len() > 1;
        let edition = self.crates[self.mods[module as usize].krate as usize].edition;
        let my_crate = self.mods[module as usize].krate;
        if glob {
            // `use *;` / `use ::*;` (2015): the path is just the `{{root}}` segment, the crate root
            // (rustc_resolve build_reduced_graph: an empty prefix imports the crate root)
            let target = if segs.is_empty() && edition < 2018 {
                self.mods[self.crates[my_crate as usize].root_mod as usize].def
            } else {
                match self.resolve_mod_path(module, global, segs, edition < 2018, true) {
                    Some(t) => t,
                    None => return false,
                }
            };
            // (a path through a name an open import may still bind waits for it)
            if import_blocked() {
                return false;
            }
            // only a module or an enum can be glob-imported (`use Alias::*` is unresolved)
            if !matches!(self.def(target).kind, DefKind::Mod | DefKind::Enum) {
                return false;
            }
            // a proc-macro crate exports only macros: a glob over it brings in no items
            let tk = self.def(target).krate;
            if tk != my_crate && self.crates[tk as usize].proc_macro {
                return true;
            }
            // (a prefix of an empty group: resolved, binds nothing)
            if self.imports[i].bound & BOUND_PREFIX_ONLY != 0 {
                return true;
            }
            // the glob's names are as visible as its `use` item (relax issue 186: a dependency's
            // `pub(crate) use crate::math::*;` gave an app's glob of that module `math`'s names)
            let gv = self.open_import_vis(i as u32);
            self.glob_import.entry((module, target)).or_insert(i as u32);
            let order = |p: &Program, t: DefId| p.glob_import.get(&(module, t)).copied().unwrap_or(u32::MAX);
            let at = self.mods[module as usize].globs().partition_point(|(t, _)| order(self, *t) <= i as u32);
            self.mods[module as usize].globs_mut().insert(at, (target, gv));
            return true;
        }
        let bind = self.imports[i].bind.unwrap_or(0);
        let (last_kind, last) = segs[segs.len() - 1];
        let mut tdef = None;
        let mut vdef = None;
        let mut src_mod: Option<u32> = None;
        if segs.len() == 1 && ((global && (edition >= 2018 || self.imports[i].ext)) || (edition >= 2018 && last_kind == SegKind::Ident)) {
            // `use ::foo` / `extern crate foo` -> extern prelude only;
            // bare `use foo` (2018+) -> lexical scope first (respecting `import_waits`), then extern prelude.
            if global {
                if let Some(c) = self.extern_crate(module, last) {
                    tdef = Some(self.mods[self.crates[c as usize].root_mod as usize].def);
                }
            } else {
                tdef = self.lookup_in_scope(module, last, true);
                vdef = if self.imports[i].bound & BOUND_SELF_ONLY != 0 { None } else { self.lookup_in_scope(module, last, false) };
            }
        } else if last_kind != SegKind::Ident {
            // a path that ends in a keyword names a module: `use super as p;`, `use crate as c;`,
            // `use super::super as a;`, `use self::super::{self as b};`
            let m = match self.resolve_mod_path(module, global, segs, edition < 2018, true) {
                Some(m) => m,
                None => return false,
            };
            tdef = Some(m);
        } else if segs.len() == 1 {
            // 2015 edition: `use x;` / `use ::x;` / `use {x, y};` name items of the crate root (Reference
            // items/use-declarations.md: "In the 2015 edition, `use` paths are relative to the crate
            // root"); extern crates are reached there too (2015 has them in the root)
            let root = self.mods[self.crates[my_crate as usize].root_mod as usize].def;
            tdef = self.lookup_in_container(root, last, true);
            vdef = self.lookup_in_container(root, last, false);
            if tdef.is_none() && vdef.is_none() {
                if let Some(c) = self.extern_crate(module, last) {
                    tdef = Some(self.mods[self.crates[c as usize].root_mod as usize].def);
                } else {
                    return !import_blocked() && self.lookup_macro_in_container(root, last);
                }
            }
        } else {
            let parent = match self.resolve_mod_path(module, global, &segs[..segs.len() - 1], edition < 2018, true) {
                Some(p) => p,
                None => return false,
            };
            if self.def(parent).kind == DefKind::Mod {
                src_mod = Some(self.def(parent).sub);
            }
            if last_kind == SegKind::SelfValue {
                // `use a::{self}` / `use a::{self as b}`: the module itself (use-declarations.md
                // [items.use.self])
                tdef = Some(parent);
            } else {
                tdef = self.lookup_in_container(parent, last, true);
                vdef = if self.imports[i].bound & BOUND_SELF_ONLY != 0 { None } else { self.lookup_in_container(parent, last, false) };
                let mdef = self.imports[i].bound & BOUND_SELF_ONLY == 0 && self.lookup_macro_in_container(parent, last);
                // rustc ignores a namespace whose binding this module cannot see when another
                // namespace is accessible (`use validate::validate;` where `validate` also holds
                // a private glob-imported module of that name, or `use zerovec::zerovec;` where
                // `zerovec` holds a private submodule and a public macro); with none accessible the
                // privacy error is reported
                if self.def(parent).kind == DefKind::Mod && (tdef.is_some() as u8 + vdef.is_some() as u8 + mdef as u8) >= 2 {
                    let sub = self.def(parent).sub;
                    let seen = |p: &Program, ns: bool| {
                        let mut q = GlobQuery { precise: true, ..Default::default() };
                        p.lookup_in_module_vis(sub, last, ns, &mut q).map_or(true, |(_, v)| p.vis_visible(v, module))
                    };
                    let (tv, vv) = (tdef.is_some() && seen(self, true), vdef.is_some() && seen(self, false));
                    if tv || vv || mdef {
                        if !tv { tdef = None; }
                        if !vv { vdef = None; }
                    }
                }
            }
            if tdef.is_none() && vdef.is_none() {
                // macros only (e.g. `use crate::log;` for macro_rules) count as resolved
                if !import_blocked() && self.imports[i].bound & BOUND_SELF_ONLY == 0 && self.lookup_macro_in_container(parent, last) {
                    return true;
                }
                return false;
            }
        }
        if tdef.is_none() && vdef.is_none() {
            return false;
        }
        // a name on the path, or the name itself, that an open import may still bind: nothing
        // is bound until that import is done (`import_waits`)
        if import_blocked() {
            return false;
        }
        // items of another proc-macro crate are invisible (only its macros are exported)
        let hidden = |p: &Program, d: Option<DefId>| d.map_or(false, |d| {
            let k = p.def(d).krate;
            k != my_crate && p.crates[k as usize].proc_macro && p.def(d).kind != DefKind::Mod
        });
        if hidden(self, tdef) {
            tdef = None;
        }
        if hidden(self, vdef) {
            vdef = None;
        }
        // a tuple struct with a field this module cannot see is imported without its constructor
        if let Some(d) = vdef {
            if self.def(d).krate == my_crate && self.tuple_ctor_hidden(d, module) {
                vdef = None;
            }
        }
        if tdef.is_none() && vdef.is_none() {
            return true;
        }
        if self.syms.str(bind) == "_" {
            // `use Trait as _;`: its methods are callable here
            if let Some(d) = tdef {
                if self.def(d).kind == DefKind::Trait {
                    let is_pub = self.imports[i].is_pub;
                    self.mods[module as usize].anon_traits_mut().push((d, is_pub));
                }
            }
            return true;
        }
        if self.imports_done && (tdef.is_some() || vdef.is_some()) {
            self.scope_cache.clear();
        }
        let (ext, ipos, ifile, injected) = (self.imports[i].ext, self.imports[i].pos, self.imports[i].file, self.imports[i].bound & BOUND_INJECTED != 0);
        let imp_vis = self.open_import_vis(i as u32);
        let normal = self.mods[module as usize].normal;
        let (vis_flag, vis_mod) = match imp_vis {
            None => (IMPORT_PUB, None),
            Some(vm) if vm == normal => (0, None),
            Some(vm) => (IMPORT_RESTRICTED, Some(vm)),
        };
        let flags = vis_flag | if ext { IMPORT_EXTERN } else { 0 };
        for (ns_type, found) in [(true, tdef), (false, vdef)] {
            let Some(d) = found else { continue };
            let (bit, clash) = if ns_type { (BOUND_TYPES, CLASH_TYPES) } else { (BOUND_VALUES, CLASH_VALUES) };
            let m = &mut self.mods[module as usize];
            let taken = if ns_type { m.types.get(&bind).copied() } else { m.values.get(&bind).copied() };
            match taken {
                None => {
                    if ns_type { m.types.insert(bind, d); } else { m.values.insert(bind, d); }
                    m.set_import_pub((bind, ns_type), flags, vis_mod);
                    self.imports[i].bound |= bit;
                }
                Some(old) => {
                    // the name is bound twice (rustc_resolve diagnostics.rs `report_conflict`)
                    if self.imports[i].bound & (clash | bit) == 0 && !injected {
                        let old_flags = m.import_pub_get(&(bind, ns_type));
                        self.imports[i].bound |= clash;
                        self.report_name_clash(bind, ns_type, old, old_flags, (ext, ipos, ifile));
                    }
                }
            }
        }
        // one namespace found while an import into the source module that binds the same name
        // is still pending (`mod parse;` + `pub use parse::parse;` at the root, imported as
        // `use crate::parse;` from a module resolved first): the other namespace may still come;
        // try again (rustc resolves each namespace of a `use` separately). The other namespace
        // may also come through a glob of `src`, from an import still open in the glob's
        // module or deeper (`use makepad_widgets::Rect`: the value `Rect`, a style fn of
        // `vector::*`, resolves while the struct `Rect` of `makepad_widgets_core::*` ->
        // `makepad_draw::*` -> .. -> `makepad_math::*` waits on an open glob): rustc's lookup
        // through a module with an unresolved glob is undetermined, not "not found"
        // (rustc_resolve ident.rs resolve_ident_in_module_unadjusted: Undetermined).
        if tdef.is_none() != vdef.is_none() && qualified && !self.import_settle {
            if let Some(src) = src_mod {
                if self.open_binding_through_globs(src, last, i) {
                    return false;
                }
            }
        }
        true
    }

    /// The injected `extern crate std;` (`core` under `#![no_std]`) of an edition 2015 root against
    /// a binding of the same name written in the crate: E0259 (an `extern crate`), E0254 (a `use`),
    /// E0260 (an item), reported on the written one.
    fn report_injected_clash(&mut self, root: u32, name: Sym) {
        let n = self.syms.str(name).to_string();
        let found = self.imports.iter().find(|i| i.module == root && i.bind == Some(name) && i.bound & BOUND_INJECTED == 0).map(|i| (i.ext, i.pos, i.file));
        let (code, file, pos) = match found {
            Some((true, pos, file)) => ("E0259", file, pos),
            Some((false, pos, file)) => ("E0254", file, pos),
            None => {
                let Some(&d) = self.mods[root as usize].types.get(&name) else { return };
                let od = self.def(d);
                if od.item.0 == u32::MAX { return; }
                let (f, item) = (od.file, od.item);
                let Some(it) = self.files.get(f as usize).and_then(|pf| pf.ast.items.get(item.0 as usize)) else { return };
                ("E0260", f, it.lo)
            }
        };
        let msg = format!("{code}: the name `{n}` is defined multiple times -- note: `{n}` must be defined only once in the type namespace of this module");
        let e = self.record_error(file, pos, "resolve", msg);
        self.errors.push(e);
    }

    /// E0252/E0254/E0255/E0259/E0260 (rustc_resolve diagnostics.rs `report_conflict`): the import
    /// `new` binds a name that `old` already bound in the module (`old_flags`: the import's flags,
    /// None for an item). The error is on the later of the two bindings.
    fn report_name_clash(&mut self, name: Sym, ns_type: bool, old: DefId, old_flags: Option<u8>, new: (bool, u32, u32)) {
        let (n_ext, npos, nfile) = new;
        let o_ext = old_flags.map_or(false, |f| f & IMPORT_EXTERN != 0);
        let o_item = old_flags.is_none();
        let code = if o_ext && n_ext {
            "E0259"
        } else if o_ext || n_ext {
            if o_item { "E0260" } else { "E0254" }
        } else if o_item {
            "E0255"
        } else {
            "E0252"
        };
        // an item bound earlier than the import resolved may come later in the source
        let (file, pos) = if o_item {
            let od = self.def(old);
            let item = od.item;
            let f = od.file;
            match self.files.get(f as usize).and_then(|pf| pf.ast.items.get(item.0 as usize)) {
                Some(it) if item.0 != u32::MAX && f == nfile && it.lo > npos => (f, it.lo),
                _ => (nfile, npos),
            }
        } else {
            (nfile, npos)
        };
        let ns = if ns_type { "type" } else { "value" };
        let n = self.syms.str(name).to_string();
        let msg = format!("{code}: the name `{n}` is defined multiple times -- note: `{n}` must be defined only once in the {ns} namespace of this module");
        let e = self.record_error(file, pos, "resolve", msg);
        self.errors.push(e);
    }

    /// Whether module `src` or a module its resolved globs reach (transitively) has an open
    /// import other than `except` that may bind `name`: one naming it, or a glob.
    fn open_binding_through_globs(&self, src: u32, name: Sym, except: usize) -> bool {
        RUN_TABLES.with(|t| {
            let mut t = t.borrow_mut();
            let pending = |&j: &u32| j as usize != except && !self.imports[j as usize].done;
            let open = |imports: &mut OpenImports| imports.glob_open(self)
                || imports.names.get(&name).is_some_and(|ids| ids.iter().any(pending));
            if self.mods[src as usize].globs().is_empty() { return open(t.open(self, src)); }
            if t.name_bits(src, name).is_some_and(|bits| bits & OPEN_NAME == 0) { return false; }
            // Reuse the queue as the list of marks to clear, including on an early
            // hit. Both open imports and resolved edges can change between queries.
            let mut walk = std::mem::take(&mut t.walk);
            t.open(self, src).visited = true;
            walk.push(src);
            let mut next = 0;
            let mut found = false;
            while next < walk.len() {
                let m = walk[next];
                next += 1;
                if open(t.open(self, m)) { found = true; break; }
                for &(g, _) in self.mods[m as usize].globs() {
                    let gd = self.def(g);
                    if gd.kind != DefKind::Mod { continue; }
                    let imports = t.open(self, gd.sub);
                    if !imports.visited { imports.visited = true; walk.push(gd.sub); }
                }
            }
            // This is a single import, so the excepted import cannot add a glob. An
            // exhausted walk has seen all the edges this root can reach for the run.
            if !found && !t.modules.is_empty() && !t.glob_names.contains_key(&src) {
                let root = t.open(self, src);
                if root.walked {
                    t.index_glob_names(self, src, &walk);
                } else {
                    root.walked = true;
                }
            }
            for m in walk.drain(..) { t.open(self, m).visited = false; }
            t.walk = walk;
            found
        })
    }

    /// Whether module `r` is `x` or inside it (lexically or as a child module).
    pub fn in_module(&self, r: u32, x: u32) -> bool {
        let mut cur = r;
        loop {
            if cur == x {
                return true;
            }
            let md = &self.mods[cur as usize];
            match md.lexical_parent.or(md.parent_mod) {
                Some(p) => cur = p,
                None => return false,
            }
        }
    }

    pub fn vis_visible(&self, v: BindVis, to: u32) -> bool {
        match v {
            None => true,
            Some(x) => self.in_module(to, x),
        }
    }

    /// The more restrictive of two visibilities (rustc: a glob import's binding has
    /// min(glob visibility, imported binding's visibility)).
    pub fn vis_min(&self, a: BindVis, b: BindVis) -> BindVis {
        match (a, b) {
            (None, x) | (x, None) => x,
            (Some(x), Some(y)) => {
                if self.in_module(x, y) {
                    Some(x)
                } else {
                    Some(y)
                }
            }
        }
    }

    /// Visibility of module `m`'s own binding `name` resolving to `d`.
    fn binding_vis(&self, m: u32, name: Sym, ns_type: bool, d: DefId) -> BindVis {
        let md = &self.mods[m as usize];
        if let Some(p) = md.import_pub_get(&(name, ns_type)) {
            if p & IMPORT_PUB != 0 { return None; }
            if p & IMPORT_RESTRICTED != 0 {
                return Some(md.import_vis_get(&(name, ns_type)).unwrap_or(self.crates[md.krate as usize].root_mod));
            }
            return Some(md.normal);
        }
        let def = self.def(d);
        if !def.is_pub { return Some(md.normal); }
        if def.krate == md.krate && def.scope == m && def.item.0 != u32::MAX {
            if let Some(it) = self.files.get(def.file as usize).and_then(|f| f.ast.items.get(def.item.0 as usize)) {
                return self.vis_module(def.file, def.scope, &it.vis());
            }
        }
        None
    }

    /// Whether this program's name resolutions recorded every import use they went through:
    /// it was made while `record_import_uses` was on, and it has been on since. The lints that
    /// read the uses (`unused_imports`) run only then: without them every import reads unused.
    pub fn import_uses_recorded(&self) -> bool {
        RECORD_IMPORT_USES.load(std::sync::atomic::Ordering::Relaxed) && self.uses_stretch == Some(RECORD_STRETCH.load(std::sync::atomic::Ordering::Relaxed))
    }

    pub fn snapshot_import_uses(&self, krate: u32) -> ImportUses {
        let own = |m: u32| self.mods[m as usize].krate == krate;
        ImportUses {
            import: self.import_used.lock().unwrap().iter().filter(|x| own(x.0)).copied().collect(),
            glob: self.glob_used.lock().unwrap().iter().filter(|x| own(x.0)).copied().collect(),
            ext: self.extern_used.lock().unwrap().iter().filter(|x| x.0 == krate).copied().collect(),
        }
    }

    pub fn reset_import_uses_for_crates(&self, fresh: &[bool], base: &[ImportUses]) {
        let keep = |m: u32| !fresh[self.mods[m as usize].krate as usize];
        self.import_used.lock().unwrap().retain(|x| keep(x.0));
        self.glob_used.lock().unwrap().retain(|x| keep(x.0));
        self.extern_used.lock().unwrap().retain(|x| !fresh[x.0 as usize]);
        for (k, uses) in base.iter().enumerate() { if fresh[k] { self.add_import_uses(uses); } }
    }

    /// Merges a body's captured resolutions into the sets read by the unused-import passes.
    pub fn add_import_uses(&self, u: &ImportUses) {
        if !u.import.is_empty() { self.import_used.lock().unwrap_or_else(|e| e.into_inner()).extend(u.import.iter().copied()); }
        if !u.glob.is_empty() { self.glob_used.lock().unwrap_or_else(|e| e.into_inner()).extend(u.glob.iter().copied()); }
        if !u.ext.is_empty() { self.extern_used.lock().unwrap_or_else(|e| e.into_inner()).extend(u.ext.iter().copied()); }
    }

    /// Whether a resolution went through the import binding `name` of module `m`.
    pub fn import_binding_used(&self, m: u32, name: Sym) -> bool {
        let u = self.import_used.lock().unwrap_or_else(|e| e.into_inner());
        u.contains(&(m, name, true)) || u.contains(&(m, name, false))
    }

    /// The imports of the program (use items and `extern crate`).
    pub fn imports_iter(&self) -> impl Iterator<Item = &Import> { self.imports.iter() }

    /// Imports of the checked crates that name nothing rustc would resolve but Relax's lenient
    /// resolution accepts: a path through `alloc` without `extern crate alloc;` (not in the extern
    /// prelude), and a macro-named import through a module that does not exist. Run once the
    /// checked crates are known; each is rustc's E0432 (with the import's index: it counts as used).
    pub fn strict_import_errors(&self, own: &[bool]) -> Vec<(usize, String)> {
        let mut out = Vec::new();
        let mut macro_binds: Option<crate::fxhash::HashSet<Sym>> = None;
        for i in 0..self.imports.len() {
            let im = &self.imports[i];
            let krate = self.mods[im.module as usize].krate;
            if !own.get(krate as usize).copied().unwrap_or(false) || im.ext || im.segs.is_empty() { continue; }
            if im.pos >= self.files[im.file as usize].src_len { continue; }
            let edition = self.crates[krate as usize].edition;
            let first_alloc = !im.global && edition >= 2018 && im.segs[0].0 == SegKind::Ident && self.syms.str(im.segs[0].1) == "alloc"
                && !self.alloc_declared(krate) && self.lookup_in_module(im.module, im.segs[0].1, true, &mut Vec::new()).is_none();
            let macro_through_missing = !im.done && !im.glob && im.segs.len() > 1
                && self.resolve_mod_path(im.module, im.global, &im.segs[..im.segs.len() - 1], edition < 2018, true).is_none()
                && !self.import_reportable(i, &mut macro_binds);
            if !first_alloc && !macro_through_missing { continue; }
            let p: Vec<&str> = im.segs.iter().map(|(k, s)| match k { SegKind::Crate => "crate", SegKind::SelfValue => "self", SegKind::Super => "super", _ => self.syms.str(*s) }).collect();
            let f = &self.files[im.file as usize];
            let pos = f.diagnostic_pos(im.pos).min(f.src_len);
            out.push((i, self.record_error(im.file, pos, "resolve", format!("E0432: unresolved import `{}`", p.join("::")))));
        }
        out
    }

    /// Whether the impls of crate `krate` take part in trait solving for code of crate `view`.
    /// rustc_middle trait_def.rs trait_impls_of_provider: a crate's session sees the impls of
    /// `tcx.crates(())`, the crates its dependency graph loaded, plus its own; a crate elsewhere in
    /// the program is not loaded there. (A JIT program holds every crate of the build, so a crate
    /// not depending on winnow must not see winnow's `impl AsRef<Bytes> for [u8]`: with it,
    /// `[u8]: AsRef<?T>` turns ambiguous in chacha20.) The std family is always loaded.
    pub fn crate_sees(&self, view: u32, krate: u32) -> bool {
        if self.codedb.is_some() && self.crates.get(view as usize).is_none() {
            return self.try_crate_sees(view, krate).expect("crate visibility metadata");
        }
        self.local_crate_sees(view, krate)
    }

    /// A sparse collection can omit the launch root or renumber its dependencies.
    pub fn root_sees(&self, root: u32, krate: u32) -> bool {
        if let Some(reader) = &self.codedb {
            return reader.root_sees(root, krate).expect("root visibility metadata");
        }
        self.local_crate_sees(root, krate)
    }

    fn local_crate_sees(&self, view: u32, krate: u32) -> bool {
        if view == krate { return true; }
        if let Some(sees) = self.codedb.as_ref().and_then(|db| db.projected_crate_sees(view, krate)) { return sees; }
        let Some(info) = self.crates.get(view as usize) else { return true };
        let bits = info.impl_view.get_or_init(|| {
            let n = self.crates.len();
            let mut bits = vec![0u64; n.div_ceil(64)];
            let mut todo = vec![view as usize];
            for (c, k) in self.crates.iter().enumerate() {
                if matches!(self.syms.str(k.name), "core" | "alloc" | "std") { todo.push(c); }
            }
            while let Some(c) = todo.pop() {
                if c >= n || bits[c / 64] & (1 << (c % 64)) != 0 { continue; }
                bits[c / 64] |= 1 << (c % 64);
                for &(_, d) in &self.crates[c].deps { todo.push(d as usize); }
            }
            bits.into_boxed_slice()
        });
        let k = krate as usize;
        k / 64 < bits.len() && bits[k / 64] & (1 << (k % 64)) != 0
    }

    /// `extern crate alloc;` is written at the root of `krate`.
    fn alloc_declared(&self, krate: u32) -> bool {
        let root = self.crates[krate as usize].root_mod;
        self.imports.iter().any(|i| i.ext && i.module == root && i.segs.len() == 1 && self.syms.str(i.segs[0].1) == "alloc")
    }

    /// Whether a path resolved through the extern prelude entry `name` of crate `krate`.
    pub fn extern_prelude_used(&self, krate: u32, name: Sym) -> bool {
        self.extern_used.lock().unwrap_or_else(|e| e.into_inner()).contains(&(krate, name))
    }

    /// Whether a resolution went through the glob import of `target` in module `m`.
    pub fn glob_import_used(&self, m: u32, target: DefId) -> bool {
        self.glob_used.lock().unwrap_or_else(|e| e.into_inner()).contains(&(m, target))
    }

    /// The paths a missing name could be imported by from module `from` (rustc's E0425
    /// "consider importing", but over the whole program: items that exist, not look-alikes): for
    /// each item named `name` in the namespace, the shortest path through public modules and
    /// public re-exports (globs included) from this crate (`crate::..`) or a dependency (by its
    /// extern name). One per item, shortest first.
    pub fn import_suggestions(&self, from: u32, name: Sym, ns_type: bool) -> Vec<String> {
        self.import_candidates(from, name, ns_type).into_iter().map(|x| x.1).collect()
    }

    /// `import_suggestions` with the items: (def, path).
    pub fn import_candidates(&self, from: u32, name: Sym, ns_type: bool) -> Vec<(DefId, String)> {
        let krate = self.mods[from as usize].krate;
        // roots: this crate, then its dependencies (extern prelude, std family included)
        let mut roots: Vec<(String, u32)> = vec![("crate".to_string(), self.crates[krate as usize].root_mod)];
        for (n, c) in &self.crates[krate as usize].deps {
            roots.push((self.syms.str(*n).to_string(), self.crates[*c as usize].root_mod));
        }
        let mut found: Vec<(DefId, String)> = Vec::new();
        let mut seen: crate::fxhash::HashSet<u32> = crate::fxhash::HashSet::default();
        let mut queue: std::collections::VecDeque<(u32, String, bool)> = std::collections::VecDeque::new();
        for (p, m) in roots {
            let own = self.mods[m as usize].krate == krate;
            queue.push_back((m, p, own));
        }
        let mut steps = 0;
        while let Some((m, path, own)) = queue.pop_front() {
            if !seen.insert(m) {
                continue;
            }
            steps += 1;
            if steps > 50_000 {
                break;
            }
            let md = &self.mods[m as usize];
            // the name here (a public binding, or any binding in this crate)
            let tbl = if ns_type { &md.types } else { &md.values };
            if let Some(&d) = tbl.get(&name) {
                let vis_ok = own || self.binding_vis(m, name, ns_type, d).is_none();
                let kind_ok = !matches!(self.def(d).kind, DefKind::Mod);
                if vis_ok && kind_ok {
                    let p = format!("{}::{}", path, self.syms.str(name));
                    match found.iter_mut().find(|x| x.0 == d) {
                        // the same item by a better path (std's facade over core / alloc, shorter)
                        Some(x) => {
                            if path_rank(&p) < path_rank(&x.1) {
                                x.1 = p;
                            }
                        }
                        None => found.push((d, p)),
                    }
                }
            }
            // public child modules and re-exported modules
            let mut subs: Vec<(Sym, DefId)> = md.types.iter().filter(|(_, d)| self.def(**d).kind == DefKind::Mod).map(|(n, d)| (*n, *d)).collect();
            subs.sort_by_key(|x| self.syms.str(x.0).to_string());
            for (n, d) in subs {
                let pub_ok = own || self.binding_vis(m, n, true, d).is_none();
                if !pub_ok {
                    continue;
                }
                let sub = self.def(d).sub;
                let own2 = own && self.mods[sub as usize].krate == krate;
                queue.push_back((sub, format!("{}::{}", path, self.syms.str(n)), own2));
            }
            // glob re-exports: the target's names are this module's
            // (a private glob of another crate's module into this crate is reached through
            // that crate's own path instead: `makepad_widgets::widget::X`, not `crate::widget::X`)
            for (t, p) in md.globs() {
                if self.def(*t).kind != DefKind::Mod {
                    continue;
                }
                let sub = self.def(*t).sub;
                let other = self.mods[sub as usize].krate != krate;
                if p.is_none() && !(own && other) || (own && !other) {
                    let own2 = own && !other;
                    queue.push_front((sub, path.clone(), own2));
                }
            }
        }
        found.sort_by_key(|x| (path_rank(&x.1), x.1.clone()));
        found
    }

    /// Relaxed Rust "imports" (relaxed-rust.md A9): a name missing from scope that names exactly
    /// one item in the program is that item, as if `use <path>;` were written at the top of the
    /// file -- when module `from` is the file's own module (an inline `mod` or a fn body's scope
    /// would need the `use` elsewhere) and the crate opted in. Records the note and the
    /// write-back; None otherwise (the strict error stands).
    pub fn relaxed_import(&self, from: u32, name: Sym, ns_type: bool, file: u32, pos: u32) -> Option<DefId> {
        let md = &self.mods[from as usize];
        if !self.crates[md.krate as usize].relaxed(self).iter().any(|f| f == "imports") {
            return None;
        }
        // the file's own module: a named module whose file is this one and that is no inline
        // module (its definition item is a `mod x;` in another file, or it is a crate root)
        if md.lexical_parent.is_some() || md.file != file {
            return None;
        }
        let def = self.def(md.def);
        let is_root = def.parent == NO_DEF;
        if !is_root && def.file == file {
            return None;
        }
        let c = self.import_candidates(from, name, ns_type);
        if c.len() != 1 {
            return None;
        }
        let (d, path) = c.into_iter().next().unwrap();
        let location = self.source_location(file, pos);
        let at = use_insert_pos(location.source.bytes());
        let (l, col) = location.source.line_col(location.span.lo);
        let code = "E0425";
        crate::relaxed::note(crate::relaxed::Note {
            at: format!("{}:{}:{}", location.source.path(), l, col),
            feature: "imports",
            code,
            msg: format!("accepted only with relaxed imports: `{}` is not in scope; will write: `use {};`", self.syms.str(name), path),
            fix: Some((location.source.path().to_string(), vec![crate::relaxed::Edit { lo: at, hi: at, text: format!("use {};\n", path) }])),
        });
        Some(d)
    }

    pub fn extern_crate(&self, module: u32, name: Sym) -> Option<u32> {
        let krate = self.mods[module as usize].krate;
        for (n, c) in &self.crates[krate as usize].deps {
            if *n == name {
                if record_import_uses() && !record_import_use(|u| u.ext.push((krate, name))) { self.extern_used.lock().unwrap_or_else(|e| e.into_inner()).insert((krate, name)); }
                return Some(*c);
            }
        }
        // `$crate` from another crate's macro: `::__relax_crate_<name>` is that crate by identity
        if let Some(cn) = self.syms.str(name).strip_prefix("__relax_crate_") {
            return self.dollar_crate(krate, cn);
        }
        None
    }

    /// The crate `$crate` of a macro defined in crate `name` denotes in code of crate `krate`
    /// (rustc: the macro's defining crate, carried by hygiene). The expansion spells it by name,
    /// and the program can hold two crates of one name: a domain relaunched after a Cargo graph
    /// change loads new revisions of changed crates next to the old ones (domain.rs load_graph).
    /// The defining crate is the one `krate` depends on (a macro reaches code only through the
    /// dependency graph), nearest first; outside that graph, the newest crate of the name (the
    /// macro table resolves a name to its newest definition).
    fn dollar_crate(&self, krate: u32, name: &str) -> Option<u32> {
        // (interned: equal names are equal symbols, and a crate's name is interned)
        let name = self.syms.get(name)?;
        let named = |k: u32| self.crates[k as usize].name == name;
        let mut seen = vec![false; self.crates.len()];
        let mut queue = std::collections::VecDeque::from([krate]);
        seen[krate as usize] = true;
        while let Some(k) = queue.pop_front() {
            if named(k) {
                return Some(k);
            }
            for &(_, d) in &self.crates[k as usize].deps {
                if !std::mem::replace(&mut seen[d as usize], true) {
                    queue.push_back(d);
                }
            }
        }
        (0..self.crates.len() as u32).rev().find(|&k| named(k))
    }

    /// Resolves a path to a container (module, enum, trait, type). `from_root`: 2015-style
    /// use paths are crate-relative.
    /// The module a visibility restricts an item declared in module `scope` to (None: `pub`,
    /// visible everywhere): private / `pub(self)` its own module, `pub(crate)` the crate root,
    /// `pub(super)` the parent, `pub(in path)` that module (rustc ty::Visibility::Restricted).
    pub fn vis_module(&self, file: u32, scope: u32, vis: &Vis) -> Option<u32> {
        let normal = self.mods[scope as usize].normal;
        match vis.kind() {
            VisKind::Pub => None,
            VisKind::Private | VisKind::SelfMod => Some(normal),
            VisKind::Crate => Some(self.crates[self.mods[normal as usize].krate as usize].root_mod),
            VisKind::Super => Some(self.mods[normal as usize].parent_mod.map_or(normal, |p| self.mods[p as usize].normal)),
            VisKind::In(p) => {
                let p = self.files[file as usize].ast.row(p);
                let segs = path_segs(self, file, p);
                let run = import_run_active().then(|| IMPORT_RUN.with(|r| r.replace(ImportRun { block: false, ..r.get() })));
                let target = self.resolve_mod_path(normal, p.global(), &segs, false, false);
                let root = self.crates[self.mods[normal as usize].krate as usize].root_mod;
                let target = target.map(|d| self.def(d)).filter(|d| d.kind == DefKind::Mod).map(|d| d.sub);
                if let Some(run) = run {
                    IMPORT_RUN.with(|r| r.set(run));
                    if target.is_none() || self.bound_mod_path(normal, p.global(), &segs) != target {
                        PROVISIONAL_VIS.with(|c| c.set(c.get().wrapping_add(1)));
                    }
                }
                Some(target.unwrap_or(root))
            }
        }
    }

    /// The module a visibility path names by bindings already made in the modules it goes through.
    /// Those stand for an import run; anything else an open import or glob may still change.
    fn bound_mod_path(&self, module: u32, global: bool, segs: &[(SegKind, Sym)]) -> Option<u32> {
        let root = self.crates[self.mods[module as usize].krate as usize].root_mod;
        let mut m = if global { root } else { module };
        for &(kind, name) in segs {
            m = match kind {
                SegKind::Crate => root,
                SegKind::SelfValue => m,
                SegKind::Super => self.mods[self.mods[m as usize].parent_mod? as usize].normal,
                SegKind::SelfType => return None,
                SegKind::Ident => {
                    let d = self.def(*self.mods[m as usize].types.get(&name)?);
                    if d.kind != DefKind::Mod { return None; }
                    d.sub
                }
            };
        }
        Some(m)
    }

    /// Is module `m` (a body's scope) inside module `target` (or `target` itself)?
    pub fn mod_within(&self, m: u32, target: u32) -> bool {
        let target = self.mods[target as usize].normal;
        let mut cur = Some(m);
        let mut guard = 0;
        while let Some(x) = cur {
            if x == target || self.mods[x as usize].normal == target {
                return true;
            }
            let md = &self.mods[x as usize];
            cur = md.lexical_parent.or(md.parent_mod);
            guard += 1;
            if guard > 256 {
                break;
            }
        }
        false
    }

    pub fn resolve_mod_path(&self, module: u32, global: bool, segs: &[(SegKind, Sym)], from_root: bool, in_use: bool) -> Option<DefId> {
        let krate = self.mods[module as usize].krate;
        let mut cur: Option<DefId> = None;
        // rustc_resolve ident.rs resolve_path_with_ribs: `super` follows only `self` and other
        // `super`s (`::super`, `crate::super` and `a::super` fail)
        let mut allow_super = !global;
        for (i, (kind, name)) in segs.iter().enumerate() {
            allow_super &= matches!(kind, SegKind::SelfValue | SegKind::Super);
            let next = if i == 0 {
                match kind {
                    SegKind::Crate => Some(self.mods[self.crates[krate as usize].root_mod as usize].def),
                    SegKind::SelfValue => Some(self.mods[self.mods[module as usize].normal as usize].def),
                    SegKind::Super if !allow_super => return None,
                    SegKind::Super => {
                        let n = self.mods[module as usize].normal;
                        let p = self.mods[n as usize].parent_mod?;
                        Some(self.mods[self.mods[p as usize].normal as usize].def)
                    }
                    SegKind::SelfType => None,
                    SegKind::Ident => {
                        if global {
                            match self.extern_crate(module, *name) {
                                Some(c) => Some(self.mods[self.crates[c as usize].root_mod as usize].def),
                                None => {
                                    let r = self.crates[krate as usize].root_mod;
                                    self.lookup_in_module(r, *name, true, &mut Vec::new())
                                }
                            }
                        } else if from_root && in_use {
                            let r = self.crates[krate as usize].root_mod;
                            match self.lookup_in_module(r, *name, true, &mut Vec::new()) {
                                Some(d) => Some(d),
                                None => match self.extern_crate(module, *name) {
                                    Some(c) => Some(self.mods[self.crates[c as usize].root_mod as usize].def),
                                    None => None,
                                },
                            }
                        } else {
                            match self.lookup_in_scope(module, *name, true) {
                                Some(d) => Some(d),
                                None => match self.extern_crate(module, *name) {
                                    Some(c) => Some(self.mods[self.crates[c as usize].root_mod as usize].def),
                                    None => None,
                                },
                            }
                        }
                    }
                }
            } else {
                let c = cur?;
                match kind {
                    SegKind::Super => {
                        let d = self.def(c);
                        if !allow_super || d.kind != DefKind::Mod {
                            return None;
                        }
                        let p = self.mods[d.sub as usize].parent_mod?;
                        Some(self.mods[p as usize].def)
                    }
                    SegKind::SelfValue => Some(c),
                    _ => self.lookup_in_container(c, *name, true),
                }
            };
            cur = next;
            cur?;
        }
        cur
    }

    /// A braced enum variant has no value constructor and lives only in the type namespace.
    pub fn variant_is_struct(&self, d: DefId) -> bool {
        let def = self.def(d);
        if def.kind != DefKind::Variant || def.item.0 == u32::MAX {
            return false;
        }
        let Some(f) = self.files.get(def.file as usize) else { return false };
        let Some(it) = f.ast.items.get(def.item.0 as usize) else { return false };
        let Some(en) = f.ast.as_enum(&it.kind) else { return false };
        f.ast.list(en.variants).get(def.sub as usize).is_some_and(|v| matches!(v.data, VariantData::Struct(_)))
    }

    /// Name in a container: module (items, imports, globs), enum (variants), trait (items).
    pub fn lookup_in_container(&self, c: DefId, name: Sym, ns_type: bool) -> Option<DefId> {
        let d = self.def(c);
        match d.kind {
            DefKind::Mod => {
                let r = self.lookup_in_module(d.sub, name, ns_type, &mut Vec::new());
                if r.is_none() && !import_blocked() { self.note_deferred_miss(d.sub, name); }
                r
            }
            DefKind::Enum => {
                for &v in &self.variants[d.sub as usize] {
                    if self.def(v).name == name && (ns_type || !self.variant_is_struct(v)) {
                        return Some(v);
                    }
                }
                None
            }
            DefKind::Trait => {
                for &v in &self.traits[d.sub as usize] {
                    if self.def(v).name == name {
                        return Some(v);
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn lookup_macro_in_container(&self, c: DefId, name: Sym) -> bool {
        let d = self.def(c);
        if d.kind == DefKind::Mod {
            return self.mods[d.sub as usize].macros().contains_key(&name);
        }
        false
    }

    /// Items + imports of a module, then its globs.
    pub fn lookup_in_module(&self, m: u32, name: Sym, ns_type: bool, visiting: &mut Vec<u32>) -> Option<DefId> {
        let _ = visiting;
        if self.codedb.is_some() && self.mods.get(m as usize).is_none() {
            use crate::codedb_front::Namespace;
            let ns = if ns_type { Namespace::Type } else { Namespace::Value };
            return self.lookup_binding(m, name, ns).expect("module binding metadata").map(|x| x.0);
        }
        if self.mods[m as usize].globs().is_empty() {
            if let Some((d, _)) = self.direct_binding(m, name, ns_type, false) { return Some(d); }
            self.import_waits(m, name, ns_type, &[]);
            return None;
        }
        self.lookup_in_module_vis(m, name, ns_type, &mut GlobQuery::default()).map(|x| x.0)
    }

    /// `name` in module `m` with its binding's visibility, through glob imports. A glob cycle
    /// is a fixpoint: a module still being looked through answers the previous pass's answer
    /// (None in the first pass) to the inner visit, and every such answer is recorded. When one
    /// of them differs from that module's final answer of the pass, the query runs again with
    /// the pass's answers as the previous ones (answers only grow: a found binding stays found,
    /// a wider one replaces a narrower); usually one pass suffices. Only the converged root
    /// answer is cached once imports are resolved.
    fn lookup_in_module_vis(&self, m: u32, name: Sym, ns_type: bool, q: &mut GlobQuery) -> Option<(DefId, BindVis)> {
        if !q.open.is_empty() {
            return self.lookup_in_module_pass(m, name, ns_type, q);
        }
        let run = import_run_active() && q.collect.is_none() && !self.mods[m as usize].globs().is_empty();
        if run {
            let known = RUN_TABLES.with(|t| {
                let t = t.borrow();
                match t.glob_name(m, name, ns_type)? {
                    GlobName::Absent => Some(None),
                    GlobName::Final if !q.precise => t.root_answers.get(&(m, name, ns_type)).and_then(|v| self.memo_hit(v.0, &v.1)),
                    _ => None,
                }
            });
            if let Some(r) = known { return r; }
        }
        // a converged answer of an earlier query: returned as it is (inserting it again would put
        // a duplicate node at the head of its chain on every repeated lookup -- MemoMap::insert
        // does not replace -- and the chains of the fixed bucket table grew without bound)
        let cacheable = self.imports_done && !q.precise && !import_run_active() && !self.mods[m as usize].globs().is_empty()
            && !self.mods[m as usize].values.contains_key(&name) && !self.mods[m as usize].types.contains_key(&name);
        if cacheable {
            if let Some(r) = self.glob_memo(m, name, ns_type) {
                return r;
            }
        }
        // first found wins between globs, so an answer can change once more after it is
        // found; the passes are bounded by the cycle (each pass settles at least one more
        // module of it) -- the bound only guards against a non-converging glob graph
        let seen = provisional_vis();
        let mut lookup = || self.memo_lookup(|| q.resolve(|q| self.lookup_in_module_pass(m, name, ns_type, q)));
        // (only a program that waits for skipped modules notes misses)
        let ((r, uses), misses) = if cacheable && !self.deferred_waits.is_empty() { keep_misses(lookup) } else { (lookup(), None) };
        if run && !q.precise && provisional_vis() == seen {
            RUN_TABLES.with(|t| {
                let mut t = t.borrow_mut();
                if matches!(t.glob_name(m, name, ns_type), Some(GlobName::Final)) { t.root_answers.insert((m, name, ns_type), (r, uses)); }
            });
        } else if cacheable && lookups_publish() {
            // (a final answer of the pass is there already)
            memo_put(&self.glob_cache, (m, name, ns_type), (r, uses, misses), |v| &v.1);
        }
        r
    }

    #[inline]
    fn direct_binding(&self, m: u32, name: Sym, ns_type: bool, precise: bool) -> Option<(DefId, BindVis)> {
        let md = &self.mods[m as usize];
        let direct = if ns_type { md.types.get(&name) } else { md.values.get(&name) };
        if let Some(&d) = direct {
            if record_import_uses() && md.has_import_pub(&(name, ns_type)) && !record_import_use(|u| u.import.push((m, name, ns_type))) { self.import_used.lock().unwrap_or_else(|e| e.into_inner()).insert((m, name, ns_type)); }
            return Some((d, if precise { self.precise_vis(m, name, ns_type, d) } else { self.binding_vis(m, name, ns_type, d) }));
        }
        None
    }

    fn lookup_in_module_pass(&self, m: u32, name: Sym, ns_type: bool, q: &mut GlobQuery) -> Option<(DefId, BindVis)> {
        let md = &self.mods[m as usize];
        // (only a module with globs is memoized)
        if md.globs().is_empty() {
            let direct = self.direct_binding(m, name, ns_type, q.precise);
            if direct.is_none() { self.import_waits(m, name, ns_type, &q.open); }
            return direct;
        }
        // A memoized module has no direct binding and has left the stack in
        // this pass. An open import can still shadow it along this route.
        if let Some(&(r, tainted)) = q.memo.get(&m) {
            if self.import_waits(m, name, ns_type, &q.open) { return None; }
            if tainted { q.taints += 1; }
            if let Some(u) = q.uses.get(&m) { self.replay_uses(u); }
            return r;
        }
        if let Some(d) = self.direct_binding(m, name, ns_type, q.precise) { return Some(d); }
        if self.import_waits(m, name, ns_type, &q.open) {
            return None;
        }
        if q.open.contains(&m) {
            let given = q.prev.get(&m).and_then(|r| r.0);
            q.hits.push((m, given));
            meet_glob_cycle();
            return given;
        }
        // a module whose globs are all resolved answers from the run's index of them
        let run = import_run_active() && q.collect.is_none();
        if run {
            if let Some(r) = self.run_glob_answer(m, name, ns_type, q.precise) { return r; }
        }
        // through globs: converged answers of earlier queries (glob graphs are wide and deep)
        let cacheable = self.imports_done && !q.precise && !import_run_active();
        if cacheable {
            if let Some(r) = self.glob_memo(m, name, ns_type) {
                return r;
            }
        }
        let (hits, taints, seen, misses) = (q.hits.len(), q.taints, provisional_vis(), misses_noted());
        q.open.push(m);
        let (r, uses) = self.memo_lookup(|| self.lookup_in_module_globs(m, name, ns_type, q));
        q.open.pop();
        // (a visibility an open import may still change makes the answer provisional too; one that
        // missed a name, or reads such an answer again, is left to a query of its own to cache: only
        // that one keeps its misses)
        let tainted = q.hits.len() != hits || q.taints != taints || provisional_vis() != seen || misses_noted() != misses;
        q.memo.insert(m, (r, tainted));
        if let Some(u) = uses.as_deref().filter(|u| !u.is_empty()) { q.uses.insert(m, u.into()); }
        // an answer that read no module still being looked through (directly or through an
        // answer that did) is final: later lookups of the name through this module take it
        // instead of walking its globs again (a miss walks every module the globs reach)
        if !tainted && cacheable && lookups_publish() {
            memo_put(&self.glob_cache, (m, name, ns_type), (r, uses, None), |v| &v.1);
        } else if !tainted && run && !q.precise {
            RUN_TABLES.with(|t| {
                let mut t = t.borrow_mut();
                if matches!(t.glob_name(m, name, ns_type), Some(GlobName::Final)) { t.glob_answers.insert((m, name, ns_type), (r, uses)); }
            });
        }
        r
    }

    /// What this thread's import fixpoint run already knows module `m`'s globs give for `name`
    /// (`m` itself does not bind it). A module looked through often is indexed once no glob it
    /// reaches is open (`RunTables::index_settled`).
    fn run_glob_answer(&self, m: u32, name: Sym, ns_type: bool, precise: bool) -> Option<Option<(DefId, BindVis)>> {
        RUN_TABLES.with(|t| {
            let mut t = t.borrow_mut();
            if t.modules.is_empty() { return None; }
            if !t.glob_names.contains_key(&m) {
                let open = t.open(self, m);
                open.visits += 1;
                if open.visits < open.index_at { return None; }
                open.index_at = open.visits.saturating_mul(2);
                if !t.index_settled(self, m) { return None; }
            }
            match t.glob_name(m, name, ns_type)? {
                GlobName::Absent => Some(None),
                GlobName::Final if !precise => t.glob_answers.get(&(m, name, ns_type)).and_then(|v| self.memo_hit(v.0, &v.1)),
                _ => None,
            }
        })
    }

    /// Whether visibility `a` is wider than `b`.
    pub fn vis_wider(&self, a: BindVis, b: BindVis) -> bool {
        match (a, b) {
            (None, Some(_)) => true,
            (Some(x), Some(y)) => x != y && self.in_module(y, x),
            _ => false,
        }
    }

    fn lookup_in_module_globs(&self, m: u32, name: Sym, ns_type: bool, q: &mut GlobQuery) -> Option<(DefId, BindVis)> {
        let md = &self.mods[m as usize];
        // a glob imports only the bindings visible to the importing module, each with
        // min(glob visibility, binding visibility); several globs importing the same item keep
        // the most visible binding (rustc_resolve imports.rs / try_define): a module's private
        // `use` never leaks through `pub use module::*`
        let mut best: Option<(DefId, BindVis)> = None;
        let collecting = q.collect == Some(m);
        if collecting { q.collected.clear(); }
        for &(g, gv) in md.globs() {
            // (the item is looked up again anyway: no need to walk the rest of the cycle)
            if met_glob_cycle() { return None; }
            let gd = self.def(g);
            let r = match gd.kind {
                DefKind::Mod => self.lookup_in_module_pass(gd.sub, name, ns_type, q),
                DefKind::Enum => self.lookup_in_container(g, name, ns_type).map(|d| (d, None)),
                _ => None,
            };
            if collecting { q.collected.push((g, r)); }
            if let Some((d, v)) = r {
                if !self.vis_visible(v, m) {
                    continue;
                }
                let v = self.vis_min(gv, v);
                if record_import_uses() && !record_import_use(|u| u.glob.push((m, g))) { self.glob_used.lock().unwrap_or_else(|e| e.into_inner()).insert((m, g)); }
                match best {
                    None => best = Some((d, v)),
                    Some((bd, bv)) => {
                        if bd == d && self.vis_wider(v, bv) {
                            best = Some((d, v));
                        }
                    }
                }
                if matches!(best, Some((_, None))) && !collecting {
                    break;
                }
            }
        }
        best
    }

    /// What each glob of module `m` gives it for `name` within `m`'s own lookup (a glob cycle back
    /// to `m` answers what `m` binds as the lookup's passes settle it, not what a lookup entering
    /// the cycle at the glob's module finds), with precise visibilities; None: `m` binds the name
    /// itself. No import uses are recorded.
    pub(crate) fn glob_answers(&self, m: u32, name: Sym, ns_type: bool) -> Option<Vec<(DefId, Option<(DefId, BindVis)>)>> {
        let md = &self.mods[m as usize];
        if if ns_type { md.types.contains_key(&name) } else { md.values.contains_key(&name) } { return None; }
        let _quiet = QuietLookups::begin();
        let mut q = GlobQuery { precise: true, collect: Some(m), ..Default::default() };
        self.lookup_in_module_vis(m, name, ns_type, &mut q);
        Some(q.collected)
    }

    /// Lexical lookup from a (possibly anonymous) module: block modules fall through to
    /// their parents; then the extern prelude, std prelude and primitive types.
    /// Traits whose methods a method call in `module` may use: the module's (and its lexical
    /// parents') items and imports, `as _` imports, glob imports (transitively) and the prelude.
    pub fn traits_in_scope(&self, module: u32) -> std::sync::Arc<crate::fxhash::HashSet<DefId>> {
        if let Some(x) = self.trait_scope.get(&module) {
            return x;
        }
        let mut set = crate::fxhash::HashSet::default();
        let mut visiting = Vec::new();
        let mut m = module;
        loop {
            self.module_traits(m, &mut set, &mut visiting);
            match self.mods[m as usize].lexical_parent {
                Some(p) => m = p,
                None => break,
            }
        }
        if let Some(pm) = self.edition_prelude(module) {
            self.module_traits(pm, &mut set, &mut visiting);
        }
        let a = std::sync::Arc::new(set);
        self.trait_scope.insert(module, a.clone());
        a
    }

    /// Traits module `m`'s scope gets from its own bindings, `as _` imports and globs, with
    /// each binding's visibility: through a glob only traits visible to the importing module
    /// count (a trait's methods are in scope only where its binding is, rustc
    /// traits_in_scope over the module's resolutions).
    fn module_traits(&self, m: u32, set: &mut crate::fxhash::HashSet<DefId>, visiting: &mut Vec<u32>) {
        let _ = visiting;
        for &(d, _, _) in self.module_trait_bindings(m, &mut TraitQuery::default()).iter() {
            set.insert(d);
        }
    }

    /// Traits module `m`'s scope binds (own bindings, `as _` imports, globs) with each
    /// binding's visibility; through a glob only traits visible to the importing module count
    /// (a trait's methods are in scope only where its binding is). `memo`: per-query results
    /// (in progress = empty, ending glob cycles).
    /// The traits module `m` binds (directly or through globs) with their visibility. A glob
    /// cycle is a fixpoint as in lookup_in_module_vis: a module still being walked gives the
    /// previous pass's set (empty in the first pass); a pass whose given sets differ from those
    /// modules' final sets runs again. Only the converged root set is cached.
    fn module_trait_bindings(&self, m: u32, q: &mut TraitQuery) -> std::sync::Arc<Vec<TraitBinding>> {
        if !q.open.is_empty() {
            return self.module_trait_bindings_pass(m, q);
        }
        if self.imports_done {
            if let Some(r) = self.trait_bind_cache.get(&m) {
                return r;
            }
        }
        for pass in 0.. {
            q.memo.clear();
            q.hits.clear();
            let r = self.module_trait_bindings_pass(m, q);
            let stale = q.hits.iter().any(|(x, given)| q.memo.get(x).map_or(false, |fin| **fin != **given));
            if !stale || pass > q.prev.len() + 1 {
                if self.imports_done {
                    self.trait_bind_cache.insert(m, r.clone());
                }
                return r;
            }
            q.prev = std::mem::take(&mut q.memo);
        }
        unreachable!()
    }

    fn module_trait_bindings_pass(&self, m: u32, q: &mut TraitQuery) -> std::sync::Arc<Vec<TraitBinding>> {
        if q.open.contains(&m) {
            let given = q.prev.get(&m).cloned().unwrap_or_default();
            q.hits.push((m, given.clone()));
            return given;
        }
        if let Some(r) = q.memo.get(&m) {
            return r.clone();
        }
        if self.imports_done {
            if let Some(r) = self.trait_bind_cache.get(&m) {
                return r;
            }
        }
        q.open.push(m);
        let md = &self.mods[m as usize];
        let mut out: Vec<TraitBinding> = Vec::new();
        let mut names: Vec<(&Sym, &DefId)> = md.types.iter().collect();
        names.sort_by_key(|x| *x.0);
        for (n, d) in names {
            if self.def(*d).kind == DefKind::Trait {
                out.push((*d, self.binding_vis(m, *n, true, *d), Some(*n)));
            }
        }
        for &(d, p) in md.anon_traits() {
            out.push((d, if p { None } else { Some(md.normal) }, None));
        }
        for &(g, gv) in md.globs() {
            let gd = self.def(g);
            if gd.kind != DefKind::Mod {
                continue;
            }
            let inner = self.module_trait_bindings_pass(gd.sub, q);
            for &(d, v, name) in inner.iter() {
                // a glob-imported trait binding whose name an explicit binding of this module
                // shadows is not in scope (rustc: its methods are unavailable); that is the
                // binding's name (`use T as Ext` is shadowed by an `Ext`, not by a `T`), and an
                // `as _` binding has none, so nothing shadows it (rustc_resolve gives an
                // underscore import a fresh name)
                if name.is_some_and(|n| md.types.get(&n).is_some_and(|x| *x != d)) { continue; }
                if self.vis_visible(v, m) {
                    let v = self.vis_min(gv, v);
                    // one entry per trait and binding name (a named one may be shadowed further
                    // out, an `as _` one not), the most visible binding
                    match out.iter().position(|x| x.0 == d && x.2 == name) {
                        Some(i) => {
                            if self.vis_wider(v, out[i].1) {
                                out[i].1 = v;
                            }
                        }
                        None => out.push((d, v, name)),
                    }
                }
            }
        }
        q.open.pop();
        let r = std::sync::Arc::new(out);
        q.memo.insert(m, r.clone());
        r
    }

    pub fn lookup_in_scope(&self, module: u32, name: Sym, ns_type: bool) -> Option<DefId> {
        if !self.imports_done || !self.body_memos.load(std::sync::atomic::Ordering::Relaxed) || import_run_active() {
            return self.lookup_in_scope_uncached(module, name, ns_type);
        }
        if let Some(r) = self.scope_cache.with(&(module, name, ns_type), |v| self.memo_hit(v.0, &v.1)).flatten() {
            if r.is_none() { self.note_scope_miss(module, name); }
            return r;
        }
        let misses = misses_noted();
        let (r, uses) = self.memo_lookup(|| self.find_in_scope(module, name, ns_type));
        // (an answer behind a miss is found again each time: `glob_cache` keeps what its globs gave)
        if lookups_publish() && misses_noted() == misses { memo_put(&self.scope_cache, (module, name, ns_type), (r, uses), |v| &v.1); }
        // (a hit notes this one too)
        if r.is_none() { self.note_scope_miss(module, name); }
        r
    }

    /// Lookup `f` for a memo: with the import uses it goes through when uses are recorded. They
    /// go where its own records would have gone and come back for the memo entry: in this
    /// thread's capture they are what `f` added to it (nested lookups add theirs there too);
    /// without one, a capture of `f`'s own passes them on to the program's sets.
    fn memo_lookup<R>(&self, f: impl FnOnce() -> R) -> (R, MemoUses) {
        if !record_import_uses() { return (f(), None); }
        let marks = IMPORT_USE_SINK.with(|s| s.borrow().as_ref().map(|u| (u.import.len(), u.glob.len(), u.ext.len())));
        let Some((i, g, e)) = marks else {
            let (r, got) = capture_import_uses(f);
            let uses = memo_uses(&got.import, &got.glob, &got.ext);
            self.add_import_uses(&got);
            return (r, Some(uses));
        };
        let r = f();
        // `f` leaves the capture it found in place (capture_import_uses restores it) and
        // only appends to it
        let uses = IMPORT_USE_SINK.with(|s| {
            let s = s.borrow();
            let u = s.as_ref().expect("a lookup's capture outlives the lookup");
            memo_uses(&u.import[i..], &u.glob[g..], &u.ext[e..])
        });
        (r, Some(uses))
    }

    /// A memo hit: its answer, its import uses recorded. None: the answer holds no uses and they
    /// are recorded now (look it up again).
    fn memo_hit<T>(&self, answer: T, uses: &MemoUses) -> Option<T> {
        if !record_import_uses() { return Some(answer); }
        self.replay_uses(uses.as_deref()?);
        Some(answer)
    }

    /// `glob_cache`'s answer for `name` in module `m` (`memo_hit`), the names its lookup missed noted.
    #[inline]
    fn glob_memo(&self, m: u32, name: Sym, ns_type: bool) -> Option<Option<(DefId, BindVis)>> {
        self.glob_cache.with(&(m, name, ns_type), |(answer, uses, misses)| {
            let answer = self.memo_hit(*answer, uses)?;
            if let Some(misses) = misses { note_misses(misses); }
            Some(answer)
        }).flatten()
    }

    /// Records a memoized answer's import uses where a lookup's own would go: in this thread's
    /// capture, without one in the program's sets (what the lookup that found the answer recorded
    /// may have been dropped with its capture: an item `par_lookups` leaves to its caller).
    fn replay_uses(&self, uses: &[MemoUse]) {
        if uses.is_empty() { return; }
        let captured = record_import_use(|u| for x in uses {
            match *x {
                MemoUse::Import(m, n, t) => u.import.push((m, n, t)),
                MemoUse::Glob(m, g) => u.glob.push((m, g)),
                MemoUse::Ext(c, n) => u.ext.push((c, n)),
            }
        });
        if captured { return; }
        for x in uses {
            match *x {
                MemoUse::Import(m, n, t) => { self.import_used.lock().unwrap_or_else(|e| e.into_inner()).insert((m, n, t)); }
                MemoUse::Glob(m, g) => { self.glob_used.lock().unwrap_or_else(|e| e.into_inner()).insert((m, g)); }
                MemoUse::Ext(c, n) => { self.extern_used.lock().unwrap_or_else(|e| e.into_inner()).insert((c, n)); }
            }
        }
    }

    /// A name a lookup did not find in module `m` may be in a module the Rust selection
    /// skipped: note which (the post-boot loader loads them if the build fails).
    fn note_deferred_miss(&self, m: u32, name: Sym) {
        if self.imports_done && !self.deferred_waits.is_empty() {
            // a deferred import of this very name: its stop modules, unconditionally ("")
            if let Some(stops) = self.deferred_binds.get(&(m, name)) { note_missing(stops, ""); }
            if let Some(waits) = self.deferred_waits.get(&m) {
                // A named import can only supply its binding above. A skipped
                // module or a glob (even one with an unresolved prefix) can
                // supply a name we have not seen yet.
                if self.skipped_files.contains_key(&m) || !self.mods[m as usize].globs().is_empty()
                    || self.imports_of_module.get(&m).is_some_and(|ids| ids.iter().any(|&i| self.imports[i as usize].glob)) {
                    note_missing(waits, self.syms.str(name));
                }
            }
        }
    }

    fn note_scope_miss(&self, module: u32, name: Sym) {
        if !self.imports_done || self.deferred_waits.is_empty() { return; }
        let mut m = module;
        loop {
            self.note_deferred_miss(m, name);
            match self.mods[m as usize].lexical_parent {
                Some(p) => m = p,
                None => break,
            }
        }
    }

    /// `name` among the items of the body blocks of `owner` that `module` sits in (the anonymous
    /// modules from `module` up to where the owner's body starts): what rustc's innermost Item
    /// ribs hold, ahead of the owner's generic parameters.
    pub fn lookup_in_body_blocks(&self, module: u32, owner: DefId, name: Sym, ns_type: bool) -> Option<DefId> {
        let mut m = module;
        while self.block_owner.get(&m) == Some(&owner) {
            if let Some(d) = self.lookup_in_module(m, name, ns_type, &mut Vec::new()) {
                return Some(d);
            }
            m = self.mods[m as usize].lexical_parent?;
        }
        None
    }

    fn lookup_in_scope_uncached(&self, module: u32, name: Sym, ns_type: bool) -> Option<DefId> {
        let r = self.find_in_scope(module, name, ns_type);
        if r.is_none() && !import_blocked() { self.note_scope_miss(module, name); }
        r
    }

    /// The lexical lookup itself: that nothing has the name is the caller's to note.
    fn find_in_scope(&self, module: u32, name: Sym, ns_type: bool) -> Option<DefId> {
        let mut m = module;
        loop {
            if let Some(d) = self.lookup_in_module(m, name, ns_type, &mut Vec::new()) {
                return Some(d);
            }
            match self.mods[m as usize].lexical_parent {
                Some(p) => m = p,
                None => break,
            }
        }
        self.lookup_in_scope_outside(module, name, ns_type)
    }

    /// The std prelude module (`prelude` of the prelude crate) and its per-edition modules
    /// (`rust_2015` .. `rust_2024`), found on the first lookup that sees them all.
    fn prelude_ids(&self) -> Option<&PreludeIds> {
        if let Some(p) = self.prelude_ids.get() { return Some(p); }
        let pc = self.prelude_crate?;
        let root = self.crates[pc as usize].root_mod;
        let pm = self.syms.get("prelude").and_then(|n| self.mods[root as usize].types.get(&n))?;
        let pmd = self.def(*pm);
        if pmd.kind != DefKind::Mod { return None; }
        let mut editions = [pmd.sub; 4];
        for (i, ed) in ["rust_2015", "rust_2018", "rust_2021", "rust_2024"].into_iter().enumerate() {
            if let Some(d) = self.syms.get(ed).and_then(|n| self.mods[pmd.sub as usize].types.get(&n)) {
                if self.def(*d).kind == DefKind::Mod { editions[i] = self.def(*d).sub; }
            }
        }
        Some(self.prelude_ids.get_or_init(|| PreludeIds { base: pmd.sub, editions }))
    }

    fn prelude_modules(&self) -> Vec<u32> {
        self.prelude_ids().map_or_else(Vec::new, |p| std::iter::once(p.base).chain(p.editions).collect())
    }

    /// The prelude the edition of `module`'s crate injects (rustc: `std::prelude::rust_20NN`);
    /// the plain `prelude` module for an edition the prelude crate has no module for.
    fn edition_prelude(&self, module: u32) -> Option<u32> {
        let p = self.prelude_ids()?;
        Some(match self.crates[self.mods[module as usize].krate as usize].edition {
            2015 => p.editions[0],
            2018 => p.editions[1],
            2021 => p.editions[2],
            2024 => p.editions[3],
            _ => p.base,
        })
    }

    /// The extern prelude, std prelude and primitive types (lookup_in_scope after the
    /// lexical modules).
    pub fn lookup_in_scope_outside(&self, module: u32, name: Sym, ns_type: bool) -> Option<DefId> {
        if ns_type {
            if let Some(c) = self.extern_crate(module, name) {
                return Some(self.mods[self.crates[c as usize].root_mod as usize].def);
            }
        }
        if let Some(pm) = self.edition_prelude(module) {
            if let Some(d) = self.lookup_in_module(pm, name, ns_type, &mut Vec::new()) {
                return Some(d);
            }
        }
        if ns_type {
            return self.primitive(name).map(|(def, _)| def);
        }
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tag {
    Fn,
    Struct,
    Union,
    Enum,
    Const,
    Static,
    TypeAlias,
    Trait,
    Impl,
    Mod,
    ForeignMod,
    Use,
    ExternCrate,
    MacroRules,
    Other,
}

fn item_tag(k: &ItemKind) -> Tag {
    match k {
        ItemKind::Fn(..) => Tag::Fn,
        ItemKind::Struct(..) => Tag::Struct,
        ItemKind::Union(..) => Tag::Union,
        ItemKind::Enum(..) => Tag::Enum,
        ItemKind::Const(..) => Tag::Const,
        ItemKind::Static(..) => Tag::Static,
        ItemKind::TypeAlias { .. } => Tag::TypeAlias,
        ItemKind::Trait { .. } => Tag::Trait,
        ItemKind::Impl { .. } => Tag::Impl,
        ItemKind::Mod(_) => Tag::Mod,
        ItemKind::ForeignMod(..) => Tag::ForeignMod,
        ItemKind::Use { .. } => Tag::Use,
        ItemKind::ExternCrate(_) => Tag::ExternCrate,
        ItemKind::MacroRules(_) => Tag::MacroRules,
        _ => Tag::Other,
    }
}

/// Blocks inside a type: array lengths and const generic arguments (`[u8; { const N: usize = 1; N }]`,
/// `S<{ .. }>`), which rustc's resolver visits like any expression.
pub fn blocks_in_ty(ast: &Ast, t: TyId, out: &mut Vec<BlockId>) {
    match ast.ty(t) {
        Ty::Path(p) => blocks_in_path(ast, p, out),
        Ty::Ref(_, _, x) | Ty::Ptr(_, x) | Ty::Slice(x) | Ty::Paren(x) => blocks_in_ty(ast, *x, out),
        Ty::Array(x, len) => {
            blocks_in_ty(ast, *x, out);
            blocks_in_expr(ast, *len, out);
        }
        Ty::Tuple(v) => {
            for x in ast.list(*v) { blocks_in_ty(ast, *x, out); }
        }
        Ty::Fn(f) => {
            let f = ast.fn_ptr(*f);
            for x in ast.list(f.params) { blocks_in_ty(ast, *x, out); }
            if let Some(r) = f.ret.get() { blocks_in_ty(ast, r, out); }
        }
        Ty::ImplTrait(b) | Ty::DynTrait(b, _) => blocks_in_bounds(ast, *b, out),
        Ty::Never | Ty::Infer | Ty::Mac(_) | Ty::ImplicitSelf | Ty::CVarArgs => {}
    }
}

pub fn blocks_in_bounds(ast: &Ast, bounds: List<Bound>, out: &mut Vec<BlockId>) {
    for b in ast.list(bounds) {
        match b {
            Bound::Trait { path, .. } => blocks_in_path(ast, path, out),
            Bound::Lifetime(_) | Bound::Use(_) => {}
        }
    }
}

pub fn blocks_in_path(ast: &Ast, p: &Path, out: &mut Vec<BlockId>) {
    if let Some(q) = ast.qself(p) {
        blocks_in_ty(ast, q.ty, out);
        if let Some(tp) = &q.trait_path.get() { blocks_in_path(ast, tp, out); }
    }
    for seg in ast.segs(p.segs) {
        blocks_in_gargs(ast, ast.seg_args(*seg), out);
    }
}

pub fn blocks_in_gargs(ast: &Ast, id: GenericArgsId, out: &mut Vec<BlockId>) {
    match ast.gargs_kind(id) {
        Some(GenericArgsKind::Angle(v)) => {
            for a in ast.list(v) {
                match a.kind() {
                    GenericArgKind::Type(t) => blocks_in_ty(ast, t, out),
                    GenericArgKind::Const(e) => blocks_in_expr(ast, e, out),
                    GenericArgKind::Binding(row) => {
                        let row = ast.row(row);
                        blocks_in_gargs(ast, row.args, out);
                        blocks_in_ty(ast, row.ty, out);
                    }
                    GenericArgKind::Constraint(row) => {
                        let row = ast.row(row);
                        blocks_in_gargs(ast, row.args, out);
                        blocks_in_bounds(ast, row.bounds, out);
                    }
                    GenericArgKind::Lifetime(_) => {}
                }
            }
        }
        Some(GenericArgsKind::Paren(row)) => {
            let ParenArgsRow { inputs: ps, ret: r } = ast.row(row);
            for x in ast.list(*ps) { blocks_in_ty(ast, *x, out); }
            if let Some(r) = &r.get() { blocks_in_ty(ast, *r, out); }
        }
        None => {}
    }
}

fn blocks_in_generics(ast: &Ast, g: &Generics, out: &mut Vec<BlockId>) {
    for p in ast.list(g.params) {
        match p.kind {
            GenericParamKind::Lifetime(_) => {}
            GenericParamKind::Type(b, d) => {
                blocks_in_bounds(ast, b, out);
                if let Some(d) = d.get() { blocks_in_ty(ast, d, out); }
            }
            GenericParamKind::Const(t, d) => {
                blocks_in_ty(ast, t, out);
                if let Some(d) = d.get() { blocks_in_expr(ast, d, out); }
            }
        }
    }
    for w in ast.list(g.where_) {
        if let WherePred::Bound { ty, bounds, .. } = w {
            blocks_in_ty(ast, *ty, out);
            blocks_in_bounds(ast, *bounds, out);
        }
    }
}

fn blocks_in_fields(ast: &Ast, fields: List<FieldDef>, out: &mut Vec<BlockId>) {
    for f in ast.list(fields) {
        blocks_in_ty(ast, f.ty, out);
        if let Some(d) = f.default.get() { blocks_in_expr(ast, d, out); }
    }
}

fn blocks_in_variant_data(ast: &Ast, d: &VariantData, out: &mut Vec<BlockId>) {
    match d {
        VariantData::Unit => {}
        VariantData::Tuple(f) | VariantData::Struct(f) => blocks_in_fields(ast, *f, out),
    }
}

/// Blocks in an item's signature positions (not its body): parameter and return types, generics,
/// fields, enum discriminants, aliased types, impl headers, constant types.
pub fn blocks_in_item_signature(ast: &Ast, kind: &ItemKind, out: &mut Vec<BlockId>) {
    match kind {
        ItemKind::Fn(s, _, _) => {
            let sig = ast.fn_sig(*s);
            blocks_in_generics(ast, &sig.generics, out);
            for p in ast.list(sig.params) { blocks_in_ty(ast, p.ty, out); }
            if let Some(r) = sig.ret.get() { blocks_in_ty(ast, r, out); }
        }
        ItemKind::Struct(_) => {
            let Some(it) = ast.as_struct(kind) else { return };
            blocks_in_generics(ast, &it.generics, out);
            blocks_in_variant_data(ast, &it.data, out);
        }
        ItemKind::Union(_) => {
            let Some(it) = ast.as_union(kind) else { return };
            blocks_in_generics(ast, &it.generics, out);
            blocks_in_fields(ast, it.fields, out);
        }
        ItemKind::Enum(_) => {
            let Some(it) = ast.as_enum(kind) else { return };
            blocks_in_generics(ast, &it.generics, out);
            for v in ast.list(it.variants) {
                blocks_in_variant_data(ast, &v.data, out);
                if let Some(d) = v.disc.get() { blocks_in_expr(ast, d, out); }
            }
        }
        ItemKind::TypeAlias(_) => {
            let Some(it) = ast.as_alias(kind) else { return };
            blocks_in_generics(ast, &it.generics, out);
            blocks_in_bounds(ast, it.bounds, out);
            if let Some(t) = it.ty.get() { blocks_in_ty(ast, t, out); }
        }
        ItemKind::Const(t, _) => {
            if let Some(t) = t.get() { blocks_in_ty(ast, t, out); }
        }
        ItemKind::Static(_, t, _) => blocks_in_ty(ast, *t, out),
        ItemKind::Impl(_) => {
            let Some(it) = ast.as_impl(kind) else { return };
            blocks_in_generics(ast, &it.generics, out);
            if let Some(tp) = &it.trait_.get() { blocks_in_path(ast, tp, out); }
            blocks_in_ty(ast, it.self_ty, out);
        }
        ItemKind::Trait(_) => {
            let Some(it) = ast.as_trait(kind) else { return };
            blocks_in_generics(ast, &it.generics, out);
            blocks_in_bounds(ast, it.supers, out);
        }
        _ => {}
    }
}

/// Blocks directly reachable from an expression (not through nested blocks' statements).
pub fn blocks_in_expr(ast: &Ast, e: ExprId, out: &mut Vec<BlockId>) {
    match &ast.expr(e).kind() {
        ExprKind::Block(b, _) | ExprKind::Unsafe(b) | ExprKind::TryBlock(b) | ExprKind::Async(_, b) | ExprKind::ConstBlock(b) | ExprKind::Loop(b, _) => {
            out.push(*b)
        }
        ExprKind::If(c, t, el) => {
            blocks_in_expr(ast, *c, out);
            out.push(*t);
            if let Some(x) = el.get() {
                blocks_in_expr(ast, x, out);
            }
        }
        ExprKind::While(row) => {
            let WhileRow { cond, body, .. } = ast.row(*row);
            blocks_in_expr(ast, *cond, out);
            out.push(*body);
        }
        ExprKind::For(row) => {
            let ForRow { iter, body, .. } = ast.row(*row);
            blocks_in_expr(ast, *iter, out);
            out.push(*body);
        }
        ExprKind::Match(x, arms) => {
            blocks_in_expr(ast, *x, out);
            for a in ast.list(*arms) {
                if let Some(g) = a.guard.get() {
                    blocks_in_expr(ast, g, out);
                }
                blocks_in_expr(ast, a.body, out);
            }
        }
        // rustc_ast/src/visit.rs walk_expr visits a `let` condition's scrutinee (`if let Err(_) =
        // f(&mut |l| { use io::Write as _; .. })`: that block's anonymous module), a range's
        // ends, `yield`'s and `box`'s operands
        ExprKind::Let(_, x) | ExprKind::Box(x) => blocks_in_expr(ast, *x, out),
        ExprKind::Range(a, b, _) => {
            if let Some(a) = a.get() {
                blocks_in_expr(ast, a, out);
            }
            if let Some(b) = b.get() {
                blocks_in_expr(ast, b, out);
            }
        }
        ExprKind::Yield(x) => {
            if let Some(x) = x.get() {
                blocks_in_expr(ast, x, out)
            }
        }
        ExprKind::Closure(row) => {
            let ClosureRow { params, ret, body, .. } = ast.row(*row);
            for p in ast.list(*params) {
                if let Some(t) = p.ty.get() { blocks_in_ty(ast, t, out); }
            }
            if let Some(r) = &ret.get() { blocks_in_ty(ast, *r, out); }
            blocks_in_expr(ast, *body, out)
        }
        ExprKind::Call(f, args) => {
            blocks_in_expr(ast, *f, out);
            for a in ast.list(*args) {
                blocks_in_expr(ast, *a, out);
            }
        }
        ExprKind::MethodCall(recv, row) => {
            blocks_in_expr(ast, *recv, out);
            blocks_in_gargs(ast, ast.seg_args(ast.row(*row).seg), out);
            for a in ast.list(ast.row(*row).args) {
                blocks_in_expr(ast, *a, out);
            }
        }
        ExprKind::Cast(x, t) => {
            blocks_in_expr(ast, *x, out);
            blocks_in_ty(ast, *t, out);
        }
        ExprKind::Path(p) => blocks_in_path(ast, p, out),
        // rustc_ast/src/visit.rs walk_expr visits Await's operand; its blocks need
        // the anonymous modules rustc_resolve/src/late.rs resolve_block enters.
        ExprKind::Paren(x) | ExprKind::Unary(_, x) | ExprKind::AddrOf(_, _, x) | ExprKind::Try(x) | ExprKind::Await(x) | ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => {
            blocks_in_expr(ast, *x, out)
        }
        // rustc_ast/src/visit.rs walk_expr: repeat counts contain lexical blocks too.
        ExprKind::Repeat(a, b) | ExprKind::Binary(_, a, b) | ExprKind::Assign(a, b) | ExprKind::AssignOp(_, a, b) | ExprKind::Index(a, b) => {
            blocks_in_expr(ast, *a, out);
            blocks_in_expr(ast, *b, out);
        }
        ExprKind::Return(x) | ExprKind::Break(_, x) => {
            if let Some(x) = x.get() {
                blocks_in_expr(ast, x, out)
            }
        }
        ExprKind::Tuple(v) | ExprKind::Array(v) => {
            for x in ast.list(*v) {
                blocks_in_expr(ast, *x, out);
            }
        }
        ExprKind::Struct(row) => {
            let row = ast.row(*row);
            let StructRow { path, base, .. } = row;
            let fields = row.fields();
            blocks_in_path(ast, path, out);
            for f in ast.list(fields) {
                blocks_in_expr(ast, f.expr, out);
            }
            if let Some(b) = base.get() {
                blocks_in_expr(ast, b, out);
            }
        }
        _ => {}
    }
}

pub fn dir_of(path: &str) -> &str {
    // std::path::is_separator: '/' (unix), '/' or '\\' (Windows)
    match path.rfind(std::path::is_separator) {
        Some(i) => &path[..i],
        None => ".",
    }
}

pub fn stem_of(path: &str) -> &str {
    let f = match path.rfind(std::path::is_separator) {
        Some(i) => &path[i + 1..],
        None => path,
    };
    match f.rfind('.') {
        Some(i) => &f[..i],
        None => f,
    }
}

/// Removes fields and enum variants whose `#[cfg(..)]` is false, as rustc's cfg-strip does before
/// anything else sees the syntax tree: struct / union / enum-variant field lists, enum variant
/// lists, struct literals and struct patterns.
/// (Layouts, field indices, derives and literal checks then all see the target's real fields.)
pub fn strip_cfg_fields(pf: &mut ParsedFile, cfg: &CfgSet) {
    let view = crate::cfg::PackedSrc { src: &pf.src, toks: &pf.toks };
    let src = Src { src: &pf.src, plain: &[], ext: &[], parts: Some(&view) };
    let ast = &mut pf.ast;
    let base = ast.bases();
    let Some((items, attrs, fn_sigs, _, cold)) = ast.cfg_arrays_mut() else { return };
    let attrs = (attrs, base[21]);
    macro_rules! strip_generics {
        ($generics:expr) => {
            strip_attrs_list(src, cfg, cold.generic_params.vec_mut(), base[19], attrs, &mut $generics.params, |p| p.attrs)
        };
    }
    for item in items {
        match item.kind {
            ItemKind::Struct(r) => {
                let row = &mut cold.struct_items[(r.id - base[40]) as usize];
                if let VariantData::Struct(f) | VariantData::Tuple(f) = &mut row.data {
                    strip_attrs_list(src, cfg, cold.field_defs.vec_mut(), base[26], attrs, f, |f| f.attrs);
                }
                strip_generics!(row.generics);
            }
            ItemKind::Union(r) => {
                let row = &mut cold.union_items[(r.id - base[41]) as usize];
                strip_attrs_list(src, cfg, cold.field_defs.vec_mut(), base[26], attrs, &mut row.fields, |f| f.attrs);
                strip_generics!(row.generics);
            }
            ItemKind::Enum(r) => {
                let row = &mut cold.enum_items[(r.id - base[42]) as usize];
                strip_attrs_list(src, cfg, cold.variants.vec_mut(), base[27], attrs, &mut row.variants, |v| v.attrs);
                let lo = row.variants.lo.wrapping_sub(base[27]) as usize;
                for v in &mut cold.variants[lo..lo + row.variants.len()] {
                    if let VariantData::Struct(f) | VariantData::Tuple(f) = &mut v.data {
                        strip_attrs_list(src, cfg, cold.field_defs.vec_mut(), base[26], attrs, f, |f| f.attrs);
                    }
                }
                strip_generics!(row.generics);
            }
            ItemKind::Fn(id, _, _) => {
                let sig = &mut fn_sigs[(id.0 - base[24]) as usize];
                strip_attrs_list(src, cfg, cold.params.vec_mut(), base[25], attrs, &mut sig.params, |p| p.attrs);
                strip_generics!(sig.generics);
            }
            ItemKind::TraitAlias(r) => strip_generics!(cold.trait_alias_items[(r.id - base[45]) as usize].generics),
            ItemKind::TypeAlias(r) => strip_generics!(cold.alias_items[(r.id - base[43]) as usize].generics),
            ItemKind::Trait(r) => strip_generics!(cold.trait_items[(r.id - base[44]) as usize].generics),
            ItemKind::Impl(r) => strip_generics!(cold.impl_items[(r.id - base[46]) as usize].generics),
            _ => {}
        }
    }
    let ParsedFile { src, toks, ast, .. } = pf;
    let view = crate::cfg::PackedSrc { src: &src[..], toks };
    strip_cfg_nodes(ast, Src { src: &src[..], plain: &[], ext: &[], parts: Some(&view) }, cfg);
}

/// cfg-strips the attribute-bearing parts of expressions and patterns (match arms, closure
/// params, struct literal fields, struct pattern fields) of a tree (a file's, or its lazily
/// parsed bodies').
pub fn strip_cfg_nodes(ast: &mut Ast, src: Src, cfg: &CfgSet) {
    let base = ast.bases();
    let Some((_, attrs, _, exprs, cold)) = ast.cfg_arrays_mut() else { return };
    let attrs = (attrs, base[21]);
    for x in exprs.iter_mut() {
        if let Some(mut arms) = x.match_arms() {
            strip_attrs_list(src, cfg, cold.arms.vec_mut(), base[11], attrs, &mut arms, |a| a.attrs);
            x.set_match_arms(arms);
        }
    }
    for row in cold.closure_exprs.iter_mut() {
        strip_attrs_list(src, cfg, cold.closure_params.vec_mut(), base[12], attrs, &mut row.params, |p| p.attrs);
    }
    for row in cold.struct_exprs.iter_mut() {
        let mut fields = row.fields();
        strip_attrs_list(src, cfg, cold.field_exprs.vec_mut(), base[10], attrs, &mut fields, |f| f.attrs());
        row.set_fields(fields);
    }
    for row in cold.struct_pats.iter_mut() {
        let mut fields = row.fields();
        strip_attrs_list(src, cfg, cold.field_pats.vec_mut(), base[13], attrs, &mut fields, |f| f.attrs());
        row.set_fields(fields);
    }
}

/// Drops the elements whose `#[cfg(..)]` attributes are false (a list of a tree being built:
/// `arr` from `base`, its attributes in `attr_arr`, the tree's attribute array, from its base).
fn strip_attrs_list<X>(src: Src, cfg: &CfgSet, arr: &mut Vec<X>, base: u32, attr_arr: (&[Attr], u32), l: &mut List<X>, attrs: impl Fn(&X) -> List<Attr>) {
    let lo = l.lo.wrapping_sub(base) as usize;
    let Some(v) = arr.get_mut(lo..lo + l.len as usize) else { return };
    if v.iter().all(|x| attrs(x).is_empty()) {
        return;
    }
    let keep: Vec<bool> = v.iter().map(|x| {
        let a = attrs(x);
        if a.is_empty() {
            return true;
        }
        let i = a.lo.wrapping_sub(attr_arr.1) as usize;
        crate::cfg::active(src, &attr_arr.0[i..i + a.len()], cfg)
    }).collect();
    let mut w = 0;
    for r in 0..keep.len() {
        if keep[r] {
            v.swap(w, r);
            w += 1;
        }
    }
    l.len = w as u32;
}

/// Per body block holding items (directly or in a block below it): (items, the blocks below it
/// that hold items), keyed by block id.
pub type BodyBlocks = HashMap<u32, (Vec<ItemId>, Vec<BlockId>)>;

/// The program's parse of a core/alloc/std file, shared with the proc-macro world (pmhost):
/// the world's own std copy was its biggest part (~33 MB of ~57 MB on counter, x64). The world
/// takes a file only with the same edition, cfg and module path and when the file's macro
/// lookups replay against its own table (as a preloaded parse must, Program::load_file).
pub struct SharedParse {
    pub pf: std::sync::Arc<ParsedFile>,
    pub used: crate::macros::MacroUse,
    pub idents: Vec<(u32, u32)>,
    pub blocks: BodyBlocks,
    pub lines: usize,
    pub edition: u16,
    pub cfg: Vec<String>,
    pub mod_path: String,
}

/// The program's std parses by path, while its load runs (`share_std_begin` .. `share_std_end`)
/// and after it (a world built again for hot reload takes them too).
/// `makepad check` records which imports its name resolutions go through (the lint
/// `unused_imports`); a run does not.
static RECORD_IMPORT_USES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The stretches of recording, counted: each switch of `set_record_import_uses` from off to on
/// starts one. A program made in one has every use of its name resolutions while it lasts.
static RECORD_STRETCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub fn record_import_uses() -> bool { RECORD_IMPORT_USES.load(std::sync::atomic::Ordering::Relaxed) && !quiet_lookups() }

/// Import resolutions captured by one body scope, without depending on the type layer's facts.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct ImportUses {
    /// Module, imported name and namespace, for the used-binding set.
    pub import: Vec<(u32, Sym, bool)>,
    /// Module and glob target, for the used-glob set.
    pub glob: Vec<(u32, DefId)>,
    /// Crate and extern-prelude name, for the used-extern set.
    pub ext: Vec<(u32, Sym)>,
}

/// One import use a memoized name lookup went through (an `ImportUses` entry).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum MemoUse {
    Import(u32, Sym, bool),
    Glob(u32, DefId),
    Ext(u32, Sym),
}

/// The import uses a memoized name lookup went through, kept with its answer: every lookup that
/// takes the answer records them, so a body's captured uses name each import its lookups go
/// through, whichever body looked the name up first (check_bodies.rs stores them per body).
/// None: the answer was found while uses were not recorded (the import replay's pause, a run);
/// a lookup while they are recorded does it again.
pub type MemoUses = Option<Box<[MemoUse]>>;

/// The (skipped module, name) pairs a memoized glob lookup missed on its way (in a visibility's
/// path), each once, in order: every lookup that takes the answer notes them. None: it missed none,
/// as nearly all (the list is boxed to keep their entries small).
pub type MemoMisses = Option<Box<Vec<(u32, String)>>>;

/// Puts a lookup's answer in its memo: the first answer stands (racing lookups of one name find
/// the same), except one that holds no uses, which an answer with its uses replaces.
fn memo_put<V: Clone>(map: &crate::conc::MemoMap<(u32, Sym, bool), V>, key: (u32, Sym, bool), v: V, uses: impl Fn(&V) -> &MemoUses) {
    let unrecorded = uses(&v).is_none();
    map.put_unless(key, v, |old| unrecorded || uses(old).is_some());
}

/// A lookup's import uses in their memo form: each once.
fn memo_uses(import: &[(u32, Sym, bool)], glob: &[(u32, DefId)], ext: &[(u32, Sym)]) -> Box<[MemoUse]> {
    let mut v: Vec<MemoUse> = import.iter().map(|&(m, n, t)| MemoUse::Import(m, n, t))
        .chain(glob.iter().map(|&(m, g)| MemoUse::Glob(m, g)))
        .chain(ext.iter().map(|&(c, n)| MemoUse::Ext(c, n)))
        .collect();
    if v.len() > 1 {
        v.sort_unstable();
        v.dedup();
    }
    v.into_boxed_slice()
}

/// Captures of the same owner combine without losing resolutions made in an earlier scope.
impl ImportUses {
    /// Appends all three kinds of use in their recording order.
    pub fn append(&mut self, mut other: ImportUses) {
        self.import.append(&mut other.import);
        self.glob.append(&mut other.glob);
        self.ext.append(&mut other.ext);
    }

    /// Sorts each kind and keeps each use once: every reader takes them as sets (the program's
    /// used sets, a stored verdict's canonical form), and a body's memo hits repeat them.
    pub fn sort_dedup(&mut self) {
        self.import.sort_unstable();
        self.import.dedup();
        self.glob.sort_unstable();
        self.glob.dedup();
        self.ext.sort_unstable();
        self.ext.dedup();
    }
}

/// One import fixpoint run's counts (`Program::import_fixpoint`): its passes for the boot trace
/// ("resolved/tried ms"), the tries that waited on an open import, the imports whose failure it
/// determined at a stall, the forced steps, and the open imports its tries waited on.
#[derive(Default)]
struct FixRun {
    passes: Vec<String>,
    waited: usize,
    failed: usize,
    forced: usize,
    /// the open imports the run's lookups waited on (`import_waits`)
    waited_on: crate::fxhash::HashSet<u32>,
}

/// This thread's import fixpoint run: whether one is running (`active`: no memo is read or
/// written), whether open imports make the names they bind wait (`block`: off for a forced
/// step's try), the import being resolved, and whether a lookup of its try waited.
#[derive(Clone, Copy)]
struct ImportRun {
    active: bool,
    block: bool,
    current: usize,
    blocked: bool,
}

/// A module's imports still open on its first lookup. Within a fixpoint run
/// imports can only close, so both wait checks just recheck the candidates.
#[derive(Default)]
struct OpenImports {
    names: HashMap<Sym, Vec<u32>>,
    globs: Vec<u32>,
    visited: bool,
    walked: bool,
    /// the lookups that went through the module's globs, and the count that tries to index them next
    visits: u32,
    index_at: u32,
}

/// Lookups through a module's globs before the names they reach are worth an index.
const INDEX_VISITS: u32 = if cfg!(test) { 1 } else { 64 };

impl OpenImports {
    fn new(p: &Program, m: u32) -> Self {
        let mut open = Self { index_at: INDEX_VISITS, ..Self::default() };
        for &j in p.imports_of_module.get(&m).map_or(&[][..], |v| &v[..]) {
            let im = &p.imports[j as usize];
            if im.done { continue; }
            if im.glob { open.globs.push(j); }
            else if let Some(b) = im.bind { open.names.entry(b).or_default().push(j); }
        }
        open
    }

    /// Whether a glob is still open. Done ones are dropped from the end of the list, each once.
    fn glob_open(&mut self, p: &Program) -> bool {
        while self.globs.last().is_some_and(|&j| p.imports[j as usize].done) { self.globs.pop(); }
        !self.globs.is_empty()
    }
}

const OPEN_NAME: u8 = 4;

/// This thread's import fixpoint run's tables.
#[derive(Default)]
struct RunTables {
    /// Full loads probe most modules repeatedly. Edits and individual import
    /// stops only touch a small cone and must not allocate a program-wide index.
    modules: Vec<Option<OpenImports>>,
    sparse: HashMap<u32, OpenImports>,
    walk: Vec<u32>,
    /// Possible names through a repeatedly searched module's settled glob edges: its table in
    /// `name_tables`. A module that only re-exports one other by glob shares that one's table.
    glob_names: HashMap<u32, u32>,
    name_tables: Vec<HashMap<Sym, u8>>,
    /// Answers for `GlobName::Final` names: those that met no module still being looked through,
    /// which hold on any route, and a query's converged ones, which hold for a query of that module.
    glob_answers: HashMap<(u32, Sym, bool), (Option<(DefId, BindVis)>, MemoUses)>,
    root_answers: HashMap<(u32, Sym, bool), (Option<(DefId, BindVis)>, MemoUses)>,
    vis: HashMap<u32, BindVis>,
    /// the open imports a lookup of the run waited on (FixRun::waited_on)
    waited_on: crate::fxhash::HashSet<u32>,
}

/// What an indexed module says of a name (`RunTables::glob_name`).
enum GlobName {
    /// nothing it reaches binds the name, or can in this run
    Absent,
    /// every binding of the name it reaches is made: a lookup's answer stands for the run
    Final,
    /// an import that was open when the module was indexed names it
    Open,
}

impl RunTables {
    /// The namespaces `name` may be bound in through indexed module `m`, and OPEN_NAME.
    fn name_bits(&self, m: u32, name: Sym) -> Option<u8> {
        let &table = self.glob_names.get(&m)?;
        Some(self.name_tables[table as usize].get(&name).copied().unwrap_or(0))
    }

    /// None: module `m` is not indexed.
    fn glob_name(&self, m: u32, name: Sym, ns_type: bool) -> Option<GlobName> {
        let bits = self.name_bits(m, name)?;
        Some(if bits & if ns_type { BOUND_TYPES } else { BOUND_VALUES } == 0 { GlobName::Absent }
            else if bits & OPEN_NAME == 0 { GlobName::Final }
            else { GlobName::Open })
    }

    /// Indexes module `m` unless a glob it reaches is still open (its edges may grow).
    fn index_settled(&mut self, p: &Program, m: u32) -> bool {
        let mut walk = std::mem::take(&mut self.walk);
        self.open(p, m).visited = true;
        walk.push(m);
        let (mut next, mut settled) = (0, true);
        while settled && next < walk.len() {
            let m = walk[next];
            next += 1;
            settled = !self.open(p, m).glob_open(p);
            for &(g, _) in p.mods[m as usize].globs() {
                let gd = p.def(g);
                if gd.kind != DefKind::Mod { continue; }
                let imports = self.open(p, gd.sub);
                if !imports.visited { imports.visited = true; walk.push(gd.sub); }
            }
        }
        if settled { self.index_glob_names(p, m, &walk); }
        for m in walk.drain(..) { self.open(p, m).visited = false; }
        self.walk = walk;
        settled
    }

    /// Import `i` is done: it makes no name wait any more (`OpenImports::glob_open` drops a glob).
    fn close(&mut self, p: &Program, i: usize) {
        let im = &p.imports[i];
        let Some(bind) = im.bind.filter(|_| !im.glob) else { return };
        let open = match self.modules.get_mut(im.module as usize) {
            Some(slot) => slot.as_mut(),
            None => self.sparse.get_mut(&im.module),
        };
        let Some(open) = open else { return };
        if let Some(ids) = open.names.get_mut(&bind) {
            while ids.last().is_some_and(|&j| p.imports[j as usize].done) { ids.pop(); }
            if ids.is_empty() { open.names.remove(&bind); }
        }
    }

    /// The module whose names are all module `m` gives: `m` binds nothing, can bind nothing in
    /// this run, and has one glob, of a module.
    fn only_glob(&mut self, p: &Program, m: u32) -> Option<u32> {
        let md = &p.mods[m as usize];
        let &[(g, _)] = md.globs() else { return None };
        let gd = p.def(g);
        let bare = gd.kind == DefKind::Mod && md.types.is_empty() && md.values.is_empty()
            && !self.open(p, m).names.values().flatten().any(|&j| !p.imports[j as usize].done);
        bare.then_some(gd.sub)
    }

    /// Only negative answers are definitive. Visibility, cycles and use recording
    /// still go through the ordinary lookup. Singles can only bind their own name
    /// and are included in both namespaces even while they are unresolved.
    fn index_glob_names(&mut self, p: &Program, src: u32, walk: &[u32]) {
        // (each wrapper on the way takes the table too; a cycle of them ends at an indexed one)
        let (mut m, table) = (src, self.name_tables.len() as u32);
        let shared = loop {
            if let Some(&t) = self.glob_names.get(&m) { break t; }
            self.glob_names.insert(m, table);
            match self.only_glob(p, m) {
                Some(next) => m = next,
                None => break table,
            }
        };
        if shared != table {
            let mut m = src;
            while self.glob_names.insert(m, shared) == Some(table) {
                m = self.only_glob(p, m).expect("a wrapper on the way to the shared table");
            }
            return;
        }
        let mut names = HashMap::default();
        for &m in walk {
            let md = &p.mods[m as usize];
            for (&name, _) in md.types.iter() { *names.entry(name).or_default() |= BOUND_TYPES; }
            for (&name, _) in md.values.iter() { *names.entry(name).or_default() |= BOUND_VALUES; }
            for (&name, ids) in &self.open(p, m).names {
                if ids.iter().any(|&i| !p.imports[i as usize].done) {
                    names.insert(name, BOUND_TYPES | BOUND_VALUES | OPEN_NAME);
                }
            }
            for &(g, _) in md.globs() {
                let gd = p.def(g);
                if gd.kind == DefKind::Enum {
                    for &v in &p.variants[gd.sub as usize] {
                        *names.entry(p.def(v).name).or_default() |= BOUND_TYPES | BOUND_VALUES;
                    }
                }
            }
        }
        self.name_tables.push(names);
    }

    fn open(&mut self, p: &Program, m: u32) -> &mut OpenImports {
        match self.modules.get_mut(m as usize) {
            Some(slot) => slot.get_or_insert_with(|| OpenImports::new(p, m)),
            None => self.sparse.entry(m).or_insert_with(|| OpenImports::new(p, m)),
        }
    }
}

thread_local! {
    static IMPORT_RUN: std::cell::Cell<ImportRun> = const { std::cell::Cell::new(ImportRun { active: false, block: false, current: usize::MAX, blocked: false }) };
    static RUN_TABLES: std::cell::RefCell<RunTables> = std::cell::RefCell::new(RunTables::default());
    /// Counts the `pub(in path)` visibilities read in an import run that an open import may still change.
    static PROVISIONAL_VIS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn provisional_vis() -> u32 { PROVISIONAL_VIS.with(|c| c.get()) }

/// Whether a lookup of the import now being resolved waited on an open import.
fn import_blocked() -> bool { IMPORT_RUN.with(|r| r.get().blocked) }

/// Whether an import fixpoint run is going on on this thread.
fn import_run_active() -> bool { IMPORT_RUN.with(|r| r.get().active) }

thread_local! {
    /// The current scope's import uses; none leaves resolution writing the program's sets.
    static IMPORT_USE_SINK: std::cell::RefCell<Option<ImportUses>> = const { std::cell::RefCell::new(None) };
}

/// Captures a resolution on this thread, or lets the caller insert into its program as before.
fn record_import_use(f: impl FnOnce(&mut ImportUses)) -> bool {
    IMPORT_USE_SINK.with(|s| match s.borrow_mut().as_mut() {
        Some(u) => { let _k = crate::zone_alloc::kept(); f(u); true }
        None => false,
    })
}

/// Runs `f` with a fresh import-use buffer and restores the previous capture, including on unwind.
pub fn capture_import_uses<R>(f: impl FnOnce() -> R) -> (R, ImportUses) {
    /// The suspended capture, retained so an unwinding body cannot leak its sink to the next one.
    struct Restore(Option<Option<ImportUses>>);
    /// Scope cleanup restores the outer capture if normal return has not already taken it.
    impl Drop for Restore {
        /// Restores the saved capture without masking a panic from the body.
        fn drop(&mut self) { if let Some(prev) = self.0.take() { IMPORT_USE_SINK.with(|s| *s.borrow_mut() = prev); } }
    }
    let mut restore = Restore(Some(IMPORT_USE_SINK.with(|s| s.replace(Some(ImportUses::default())))));
    let r = f();
    let prev = restore.0.take().unwrap_or_default();
    let got = IMPORT_USE_SINK.with(|s| s.replace(prev)).unwrap_or_default();
    (r, got)
}

/// Runs `f` with this thread's capture set aside: the uses `f` records go to the program's sets,
/// as they do outside a body. Item text lowered on a cell's miss path (relax_types body_facts.rs
/// item_text) belongs to the crate's interface, not to the body whose lookup first needed it.
pub fn outside_capture<R>(f: impl FnOnce() -> R) -> R {
    /// The set-aside capture, put back on return and on unwind.
    struct Restore(Option<ImportUses>);
    impl Drop for Restore {
        fn drop(&mut self) { let prev = self.0.take(); IMPORT_USE_SINK.with(|s| *s.borrow_mut() = prev); }
    }
    let prev = IMPORT_USE_SINK.with(|s| s.borrow_mut().take());
    if prev.is_none() { return f(); }
    let _restore = Restore(prev);
    f()
}

thread_local! {
    static QUIET_LOOKUPS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}
/// Lookups that are no uses of what they find (a typo suggestion's scan of every name in scope:
/// rustc's lookup_typo_candidate records no import use) while one lives on this thread: nothing
/// is recorded, and nothing goes to the lookup caches (a cached answer records no use when a
/// real lookup takes it later).
pub struct QuietLookups(());
impl QuietLookups {
    pub fn begin() -> Self {
        QUIET_LOOKUPS.with(|q| q.set(q.get() + 1));
        QuietLookups(())
    }
}
impl Drop for QuietLookups {
    fn drop(&mut self) { QUIET_LOOKUPS.with(|q| q.set(q.get() - 1)); }
}
pub(crate) fn quiet_lookups() -> bool { QUIET_LOOKUPS.with(|q| q.get() != 0) }

thread_local! {
    /// Whether the item this thread looks up ahead of its turn (`look_ahead`) met a glob cycle;
    /// None: the thread looks nothing up ahead.
    static AHEAD_CYCLE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// What a module of a glob cycle binds depends on the module its first lookup entered the cycle
/// at: that answer is cached and later lookups take it. Only lookups in source order may choose it.
fn meet_glob_cycle() { AHEAD_CYCLE.with(|c| if c.get().is_some() { c.set(Some(true)); }) }

/// Whether the item looked up ahead on this thread met a glob cycle: its answer is not taken.
fn met_glob_cycle() -> bool { AHEAD_CYCLE.with(|c| c.get()) == Some(true) }

/// Whether this thread's lookups may put their answers in the shared caches.
fn lookups_publish() -> bool { !quiet_lookups() && !met_glob_cycle() }

/// What an item's lookups noted on their thread: import uses, and names missed in skipped modules.
#[derive(Default)]
pub(crate) struct LookupNotes {
    uses: ImportUses,
    misses: Vec<(u32, String)>,
}

impl LookupNotes {
    pub(crate) fn is_empty(&self) -> bool {
        self.uses.import.is_empty() && self.uses.glob.is_empty() && self.uses.ext.is_empty() && self.misses.is_empty()
    }

    /// Notes them on this thread, as if it had done the lookups itself.
    pub(crate) fn note(mut self, prog: &Program) {
        if !record_import_use(|u| u.append(std::mem::take(&mut self.uses))) { prog.add_import_uses(&self.uses); }
        if !self.misses.is_empty() { note_misses(&self.misses); }
    }
}

/// Runs `f`, which looks items up ahead of their turn and calls `ahead_notes` after each. This
/// thread's own notes are set aside meanwhile and come back also when `f` unwinds. `quiet`: whether
/// the lookups are no uses (`QuietLookups`), as they are on the thread whose items these are.
pub(crate) fn look_ahead<R>(quiet: bool, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<(Vec<(u32, String)>, usize)>, Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            AHEAD_CYCLE.with(|c| c.set(self.1));
            if let Some(saved) = self.0.take() { missing_restore(saved); }
        }
    }
    let _restore = Restore(Some(missing_save()), AHEAD_CYCLE.with(|c| c.replace(Some(false))));
    let _quiet = quiet.then(QuietLookups::begin);
    capture_import_uses(f).0
}

/// What the lookups since the last call noted; None when one of them met a glob cycle: the item
/// must be looked up again at its turn, and nothing it noted counts.
pub(crate) fn ahead_notes() -> Option<LookupNotes> {
    let cycle = AHEAD_CYCLE.with(|c| c.replace(Some(false))) == Some(true);
    let uses = IMPORT_USE_SINK.with(|s| s.borrow_mut().as_mut().map(std::mem::take)).unwrap_or_default();
    let misses = take_missing();
    (!cycle).then_some(LookupNotes { uses, misses })
}

pub fn set_record_import_uses(on: bool) {
    if !RECORD_IMPORT_USES.swap(on, std::sync::atomic::Ordering::Relaxed) && on { RECORD_STRETCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
}
/// The import replay's own lookups are no uses (rsim.rs run_import_sim): it holds the recording
/// back while it runs, within the stretch. Returns whether it was on, for `resume_import_uses`.
fn pause_import_uses() -> bool { RECORD_IMPORT_USES.swap(false, std::sync::atomic::Ordering::Relaxed) }
fn resume_import_uses(was: bool) { RECORD_IMPORT_USES.store(was, std::sync::atomic::Ordering::Relaxed); }

static SHARED_STD: relax_session::sync::Mutex<Option<HashMap<String, std::sync::Arc<SharedParse>>>> = relax_session::sync::Mutex::new(None);

static SHARED_CV: relax_session::sync::Condvar = relax_session::sync::Condvar::new();
/// the program's std load is running: the world waits for its files
static SHARING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The program's load starts: its core/alloc/std parses are offered to the proc-macro world.
pub fn share_std_begin() {
    SHARED_STD.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::default);
    SHARING.store(true, std::sync::atomic::Ordering::Release);
}

/// Threads blocked until the proc-macro world is built (pmhost::world). While one waits, the
/// world must not wait for the program's std parses: the waiter may be the very parse worker
/// (a prescan's bang expansion) or loader those parses wait on. An old tree whose macro crates
/// differ from the loader's build (no native macros: every bang is JIT-hosted) stalled 10 s per
/// std file that way, with no CPU and no output.
static WORLD_WAITERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Held by a thread waiting for the proc-macro world: the world parses its std files itself.
pub struct WorldWait(());
impl WorldWait {
    pub fn begin() -> WorldWait {
        let _g = SHARED_STD.lock().unwrap_or_else(|e| e.into_inner());
        WORLD_WAITERS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        SHARED_CV.notify_all();
        WorldWait(())
    }
}
impl Drop for WorldWait {
    fn drop(&mut self) {
        WORLD_WAITERS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// The program's std crates are loaded: a world still waiting for a file the program did not
/// load parses it itself.
/// Drops the std parses shared during the load (a settle rebuild; a later proc-macro world parses
/// what it needs again). Nothing while a load shares them.
pub fn drop_shared_std() {
    let m = {
        let mut g = SHARED_STD.lock().unwrap_or_else(|e| e.into_inner());
        if SHARING.load(std::sync::atomic::Ordering::Acquire) { return; }
        g.take()
    };
    drop(m);
}

pub fn share_std_end() {
    let _g = SHARED_STD.lock().unwrap_or_else(|e| e.into_inner());
    SHARING.store(false, std::sync::atomic::Ordering::Release);
    SHARED_CV.notify_all();
}

fn shared_std_put(path: &str, sp: SharedParse) {
    let mut g = SHARED_STD.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(m) = g.as_mut() {
        m.insert(path.to_string(), std::sync::Arc::new(sp));
    }
    load_step();
    SHARED_CV.notify_all();
}

/// Steps of this process's loads: each file the preload pool scans or parses, each file a loader
/// loads, each std parse the program shares. The proc-macro world's wait for a std parse of the
/// program's ends as a stall only when no step was taken for its interval (`shared_std_wait`): a
/// load that moves, however slowly (a child of a `check -p` on two cores of a full machine, std
/// taken from its images), is waited for.
static LOAD_STEPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A load took a step (`LOAD_STEPS`).
pub(crate) fn load_step() {
    LOAD_STEPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// How long the loads may take no step while the world waits for a std parse of the program's
/// before the wait counts as a cycle (`shared_std_wait`).
const STD_WAIT_STALL: std::time::Duration = std::time::Duration::from_secs(10);

/// What the world's wait for one of the program's std parses came to.
enum StdWait {
    Shared(std::sync::Arc<SharedParse>),
    /// the program's load does not share it (it ended, or never shares; a thread waits for the
    /// world): the world parses it itself
    Alone,
    /// no load took a step for the interval: a wait cycle between the world and the load
    Stalled,
}

/// The program's parse of `path`, waiting for it while the program's std load runs.
fn shared_std_wait(path: &str) -> Option<std::sync::Arc<SharedParse>> {
    match shared_std_wait_on(path, || LOAD_STEPS.load(std::sync::atomic::Ordering::Relaxed), STD_WAIT_STALL) {
        StdWait::Shared(sp) => Some(sp),
        StdWait::Alone => None,
        StdWait::Stalled => {
            // never silent: a stall here is a wait cycle between the world and the load
            eprintln!("relax: the proc-macro world waited for the program's parse of {}, and no load took a step for {} s; parsing it itself", path, STD_WAIT_STALL.as_secs());
            None
        }
    }
}

/// `shared_std_wait` with its loads' step count (`steps`, read as it starts and at the end of each
/// interval) and the interval with no step that is a stall.
fn shared_std_wait_on(path: &str, mut steps: impl FnMut() -> u64, stall: std::time::Duration) -> StdWait {
    let mut g = SHARED_STD.lock().unwrap_or_else(|e| e.into_inner());
    let mut seen = steps();
    loop {
        let Some(m) = g.as_ref() else { return StdWait::Alone };
        if let Some(sp) = m.get(path) {
            return StdWait::Shared(sp.clone());
        }
        if !SHARING.load(std::sync::atomic::Ordering::Acquire) || WORLD_WAITERS.load(std::sync::atomic::Ordering::Acquire) != 0 {
            return StdWait::Alone;
        }
        let (ng, to) = SHARED_CV.wait_timeout(g, stall).unwrap_or_else(|e| e.into_inner());
        g = ng;
        if to.timed_out() {
            // a program that registered a graph but loads no std (never expected), or a cycle:
            // no step for the interval, and the file is not here
            let now = steps();
            if now == seen && g.as_ref().map_or(true, |m| !m.contains_key(path)) {
                return StdWait::Stalled;
            }
            seen = now;
        }
    }
}

/// Owned parse inputs. No Program/Interner borrow survives the unit lock. MacroTable is
/// an immutable Arc snapshot (writers use Arc::make_mut); its scope memo is a OnceLock.
/// FileCtx and MacroScope are created below, exclusively on the parsing thread.
pub struct ParseSnapshot {
    pub old: u32,
    pub path: String,
    pub edition: u16,
    pub kname: String,
    pub mod_path: String,
    /// where the file's `mod x;` items look for their files
    pub dir: String,
    /// the crate's root file
    pub root: String,
    /// the import changes of the files edited together with this one (share_import_edits)
    pub together: Vec<crate::macros::ImportEdit>,
    pub cfg: CfgSet,
    pub macros: std::sync::Arc<crate::macros::MacroTable>,
    pub reuse: std::sync::Arc<crate::parse_work::Reuse>,
    pub previous: Option<std::sync::Arc<ParsedFile>>,
    pub context: std::sync::Arc<crate::source_context::Context>,
    /// the regions of the text to parse that count their lines from another text (LineOrigins)
    pub line_origins: crate::parser::LineOrigins,
}
/// Files edited together: each parse sees the imports the others write.
pub fn share_import_edits<'a>(snapshots: &mut [Option<ParseSnapshot>], sources: impl Iterator<Item = &'a [u8]>) {
    if snapshots.len() < 2 { return; }
    let together: Vec<_> = snapshots.iter().zip(sources).filter_map(|(s, src)| crate::preload::import_edit(s.as_ref()?, src)).collect();
    if together.is_empty() { return; }
    for s in snapshots.iter_mut().flatten() { s.together = together.clone(); }
}

impl ParseSnapshot {
    pub fn parse(&self, src: Vec<u8>) -> Result<FileVersion, String> {
        // classify may ask for old lazy bodies. Complete their OnceLock off the unit lock
        // too; concurrent lazy compilers use this same synchronized immutable result.
        // Identifier interning remains Program::part_idents' job under the unit lock.
        if let Some(old) = &self.previous {
            let _timing = crate::parse_work::time(1);
            old.part(&self.cfg);
        }
        let verify = crate::builtins::parse_verify();
        let full_src = verify.then(|| src.clone());
        let session = crate::parse_work::Session::new(self.reuse.clone());
        let mut v = self.parse_full(src)?;
        v.reuse = session.finish();
        if let Some(src) = full_src {
            let full = self.parse_full(src)?;
            // Exact arenas, source, tokens, expansion/hygiene maps and prepared indexes:
            // position mistakes must not be hidden by a normalized text comparison.
            assert_eq!(format!("{:?}", v.pf.ast), format!("{:?}", full.pf.ast), "parse reuse AST mismatch: {}", self.path);
            assert_eq!(&*v.pf.src, &*full.pf.src);
            assert_eq!(v.pf.toks.iter().map(|t| (t.kind, t.lo, t.hi)).collect::<Vec<_>>(), full.pf.toks.iter().map(|t| (t.kind, t.lo, t.hi)).collect::<Vec<_>>());
            assert_eq!(v.pf.exp_map, full.pf.exp_map);
            assert_eq!(v.pf.tok_origin, full.pf.tok_origin);
            assert_eq!(v.pf.token_origins, full.pf.token_origins);
            assert_eq!(v.pf.rules_exp, full.pf.rules_exp);
            assert_eq!(v.pf.body_origin, full.pf.body_origin);
            assert_eq!(v.pf.meta_origin, full.pf.meta_origin);
            assert_eq!(v.pf.pm_editions, full.pf.pm_editions);
            assert_eq!(v.idents, full.idents);
            let defs = |v: &FileVersion| v.macros.iter().map(|d| format!("{:?}:{:?}:{}:{}:{:?}:{}:{:?}", d.name, d.krate, d.exported, d.builtin, d.def_file, d.def_pos, crate::crate_image::encode(&d.rules))).collect::<Vec<_>>();
            assert_eq!(defs(&v), defs(&full));
            assert_eq!(v.blocks, full.blocks);
        }
        Ok(v)
    }

    /// A file whose items are `stream` (tokens built by the caller, a proc-macro-like
    /// expansion), with `src` as the file's own text (the tokens' file-0 spans point into it:
    /// diagnostics name it).
    pub fn parse_tokens(&self, src: Vec<u8>, stream: crate::pm_tokens::TokenStream) -> Result<FileVersion, String> {
        let Self { old, path, edition, kname, mod_path, cfg, macros, .. } = self;
        let mut bctx = crate::builtins::FileCtx::new(kname, path, mod_path, cfg);
        bctx.line_origins = self.line_origins.clone();
        let bctx = std::rc::Rc::new(bctx);
        let context = self.context.edited(path, src.into());
        let (mut pf, used) = crate::parser::parse_token_stream(stream, path, *edition, Some(crate::macros::MacroScope::new(macros.clone())), bctx, context.sources().clone(), false)
            .map_err(|(span, m)| format!("{}:{}: {}", path, span.lo, m))?;
        let prep = prepare_file(&mut pf, cfg);
        let local = used.map(|u| u.local).unwrap_or_default();
        Ok(FileVersion { old: *old, path: path.clone(), pf, blocks: prep.blocks, idents: prep.idents, macros: local, imports: None, reuse: Default::default(), context })
    }

    pub fn parse_full(&self, src: Vec<u8>) -> Result<FileVersion, String> {
        let Self { old, path, edition, kname, mod_path, cfg, macros, .. } = self;
        let mut bctx = crate::builtins::FileCtx::new(kname, path, mod_path, cfg);
        bctx.line_origins = self.line_origins.clone();
        let bctx = std::rc::Rc::new(bctx);
        let imports = crate::preload::import_edit(self, &src);
        let mut macros = macros.clone();
        if imports.is_some() || !self.together.is_empty() {
            let table = std::sync::Arc::make_mut(&mut macros);
            for e in self.together.iter().chain(&imports) { table.apply_import_edit(e); }
        }
        // The text the crate's context holds keeps that context, unless a demand load's outline
        // reuse for this file is still on it (the load's plan has not completed): parse (the
        // reload) holds its own session over this parse, and the context would open the load's
        // as a second one ("nested reload parse": an app that started on the saved text and then
        // got that save as an edit).
        let unchanged = self.context.sources().find(path).and_then(|id| self.context.sources().get(id).ok()).is_some_and(|old| old.src.as_ref() == src);
        let context = if unchanged && !self.context.holds_outline_reuse(path) { self.context.clone() } else { self.context.edited(path, src.clone().into()) };
        let (mut pf, used) = context.parse(src, None, *edition,
            Some(crate::macros::MacroScope::new(macros)), bctx, false)?;
        let used = used.unwrap();
        let prep = prepare_file(&mut pf, cfg);
        Ok(FileVersion { old: *old, path: path.clone(), pf, blocks: prep.blocks, idents: prep.idents, macros: used.local, imports, reuse: Default::default(), context })
    }
}

/// What a crate-level check judges (relax_types item_checks, check.rs crate_level_errors): every
/// item of the own crates (`makepad check`, a run's app check), or only those of some files of
/// them (a live edit's new texts: reload.rs). A module's, a block's and a trait's items are in
/// one file, so an edit's files hold every scope its items can collide or go wrong in. The items
/// an `include!` brings into a module are its includer's (its parse holds them), and a save of
/// the included file is an edit of the includer (reload.rs include_edits).
#[derive(Clone, Copy)]
pub struct Judged<'a> {
    pub own: &'a [bool],
    /// None: every file of the own crates
    pub files: Option<&'a [u32]>,
}

impl<'a> Judged<'a> {
    pub fn crates(own: &'a [bool]) -> Self {
        Judged { own, files: None }
    }
    pub fn files(own: &'a [bool], files: &'a [u32]) -> Self {
        Judged { own, files: Some(files) }
    }
    pub fn has_crate(&self, k: u32) -> bool {
        self.own.get(k as usize).copied().unwrap_or(false)
    }
    /// Whether file `f` is judged: its crate is an own one and, for an edit, it is one of its files.
    pub fn has_file(&self, prog: &Program, f: u32) -> bool {
        prog.is_current_version(f) && self.has_crate(prog.file_crate.get(f as usize).copied().unwrap_or(u32::MAX)) && self.files.map_or(true, |fs| fs.contains(&f))
    }
    /// The files judged, by index.
    pub fn file_ids(self, prog: &'a Program) -> impl Iterator<Item = u32> + 'a {
        let all = self.files.is_none().then(|| 0..prog.files.len() as u32);
        all.into_iter().flatten().chain(self.files.into_iter().flatten().copied()).filter(move |&f| self.has_file(prog, f))
    }
    /// The defs to look at, in definition order: every def (a check skips other crates' by
    /// `has_crate`), or those of the files judged (from the per-file index).
    pub fn defs(self, prog: &'a Program) -> impl Iterator<Item = DefId> + 'a {
        let all = self.files.is_none().then(|| 0..prog.defs.len() as u32);
        let some = self.files.map(|fs| {
            let mut v: Vec<u32> = fs.iter().flat_map(|&f| prog.defs_in_file(f).iter().copied()).collect();
            v.sort_unstable();
            v
        });
        all.into_iter().flatten().chain(some.into_iter().flatten()).map(DefId).filter(move |&d| prog.is_live_def(d))
    }
}

/// A parsed next version of a loaded file (hot reload: Program::parse_version / commit_version).
pub struct FileVersion {
    pub old: u32,
    pub path: String,
    pub pf: ParsedFile,
    blocks: BodyBlocks,
    idents: Vec<(u32, u32)>,
    macros: Vec<crate::macros::MacroRef>,
    imports: Option<crate::macros::ImportEdit>,
    pub reuse: std::sync::Arc<crate::parse_work::Reuse>,
    pub context: std::sync::Arc<crate::source_context::Context>,
}

/// What the loader needs from a parsed file besides its tree, computed right after the parse
/// (on the parse worker for files parsed ahead): the tree is cfg-stripped (fields, body
/// statements), `idents` are the distinct identifier / lifetime names in first-occurrence order
/// (interning them in that order assigns the same symbols as interning every token), `blocks`
/// the body blocks item collection visits.
pub struct FilePrep {
    pub idents: Vec<(u32, u32)>,
    pub blocks: BodyBlocks,
    /// newlines in the file and its expansion text (the boot report's line count)
    pub lines: usize,
}

/// Writes the image of a final file `pf` (cfg-stripped, its lazy part parsed if it has one) and of
/// its part, and maps them (ImageSink): its parse arrays leave the heap. On a parse worker, while it
/// still owns the parse (preload::parse_job), or at publication (Program::map_image). The bytes
/// written (0: no image, the arrays stay on the heap).
pub(crate) fn write_image(sink: &std::sync::Arc<dyn crate::parser::ImageSink>, path: &str, pf: &mut ParsedFile) -> usize {
    let Some(mut bytes) = sink.file(path, pf) else { return 0 };
    pf.sink = Some(sink.clone());
    // the parsed part is still exclusively owned here
    if let Some(mut part) = pf.part.take() {
        let mut tail = &mut pf.ast;
        while tail.part.get().is_some_and(|a| a.part.get().is_some()) { tail = tail.part.get_mut().unwrap(); }
        let mut ast = tail.part.take().expect("parsed part AST");
        bytes += sink.part(pf, &mut part, &mut ast);
        let mut tail = &mut pf.ast;
        while tail.part.get().is_some() { tail = tail.part.get_mut().unwrap(); }
        assert!(tail.part.set(ast).is_ok());
        assert!(pf.part.set(part).is_ok());
    }
    bytes
}

pub fn prepare_file(pf: &mut ParsedFile, cfg: &CfgSet) -> FilePrep {
    let _profile = crate::load_profile::span(cfg.session.runtime.profile, "prepare-file", "cfg / identifiers / bodies");
    let _timing = crate::parse_work::time(5);
    strip_cfg_fields(pf, cfg);
    let idents = ident_ranges(pf);
    let blocks = body_blocks(pf, cfg);
    let lines = pf.src.iter().filter(|&&b| b == b'\n').count();
    FilePrep { idents, blocks, lines }
}

/// Byte ranges of the distinct identifier names (raw identifiers without `r#`, lifetimes without
/// the quote), in first-occurrence order.
fn ident_ranges(pf: &ParsedFile) -> Vec<(u32, u32)> {
    let mut seen: crate::fxhash::HashSet<&[u8]> = Default::default();
    let mut out = Vec::new();
    for t in pf.toks.iter() {
        let (lo, bytes) = match t.kind {
            crate::lexer::T::Lifetime => (t.lo + 1, pf.bytes(t.lo + 1, t.hi)),
            crate::lexer::T::Ident | crate::lexer::T::RawIdent => {
                let bytes = pf.bytes(t.lo, t.hi);
                match bytes.strip_prefix(b"r#") {
                    Some(name) => (t.lo + 2, name),
                    None => (t.lo, bytes),
                }
            }
            _ => continue,
        };
        if seen.insert(bytes) { out.push((lo, t.hi)); }
    }
    out
}

/// Append items in pre-order for a block's carry key. Nested body blocks have their own keys.
fn block_item_ids(ast: &Ast, items: &[ItemId], key: &mut Vec<u32>) {
    for &item in items {
        key.push(item.0);
        let children = match &ast.item(item).kind {
            ItemKind::Trait(r) => ast.row(*r).items,
            ItemKind::Impl(r) => ast.row(*r).items,
            ItemKind::Mod(Opt::Some(items)) => *items,
            ItemKind::ForeignMod(r) => ast.row(*r).items,
            _ => continue,
        };
        block_item_ids(ast, ast.list(children), key);
    }
}

/// The blocks of an item's signature and its body, which can hold items.
pub(crate) fn item_blocks(ast: &Ast, kind: &ItemKind, out: &mut Vec<BlockId>) {
    blocks_in_item_signature(ast, kind, out);
    match kind {
        ItemKind::Fn(_, body, _) if let Some(b) = body.get() => out.push(b),
        // `const _: () = { impl X { .. } };` (bitflags and friends put impls there)
        ItemKind::Const(_, e) | ItemKind::Static(_, _, e) => if let Some(e) = e.get() { blocks_in_expr(ast, e, out) },
        _ => {}
    }
}

/// cfg-strips every body block (like rustc before type checking: inactive `let` / expression
/// statements are removed, active ones lose the wrapper) and indexes the blocks that hold items.
fn body_blocks(pf: &mut ParsedFile, cfg: &CfgSet) -> BodyBlocks {
    let mut out = BodyBlocks::default();
    let mut roots = Vec::new();
    let testing = cfg.set.iter().any(|x| x == "test");
    for it in &pf.ast.items {
        match &it.kind {
            // a #[test] fn outside a test build is not compiled: the items and imports in its
            // body do not exist (rustc removes it before resolution)
            ItemKind::Fn(..) if !testing && crate::cfg::is_test(pf.src_view(), pf.ast.list(it.attrs)) => {}
            _ => item_blocks(&pf.ast, &it.kind, &mut roots),
        }
    }
    let ParsedFile { src, toks, ast, .. } = pf;
    let view = crate::cfg::PackedSrc { src: &src[..], toks };
    let src = Src { src: &src[..], plain: &[], ext: &[], parts: Some(&view) };
    for b in roots {
        walk_body_block(ast, src, cfg, b, &mut out);
    }
    out
}

/// cfg-strips a lazily parsed fn body (ParsedFile::part; it holds no items).
pub fn strip_body_block(ast: &mut Ast, src: Src, cfg: &CfgSet, b: BlockId) {
    let mut out = BodyBlocks::default();
    walk_body_block(ast, src, cfg, b, &mut out);
}

fn walk_body_block(ast_m: &mut Ast, src: Src, cfg: &CfgSet, b: BlockId, out: &mut BodyBlocks) -> bool {
    strip_cfg_stmts(ast_m, src, cfg, b);
    let mut items = Vec::new();
    let mut sub_blocks = Vec::new();
    {
        let ast = &*ast_m;
        for s in ast.stmts(b) {
            match s {
                Stmt::Item(i) => items.push(*i),
                Stmt::Expr(_, e) => blocks_in_expr(ast, *e, &mut sub_blocks),
                Stmt::Let(r) => {
                    let LetStmt { init, else_, ty, .. } = ast.row(*r);
                    if let Some(t) = &ty.get() {
                        blocks_in_ty(ast, *t, &mut sub_blocks);
                    }
                    if let Some(e) = &init.get() {
                        blocks_in_expr(ast, *e, &mut sub_blocks);
                    }
                    if let Some(eb) = &else_.get() {
                        sub_blocks.push(*eb);
                    }
                }
                Stmt::Empty | Stmt::Attrs(..) => {}
            }
        }
    }
    let mut kept = Vec::new();
    for sb in sub_blocks {
        if walk_body_block(ast_m, src, cfg, sb, out) {
            kept.push(sb);
        }
    }
    if items.is_empty() && kept.is_empty() {
        return false;
    }
    out.insert(b.0, (items, kept));
    true
}

/// cfg-strips the statements of a fn-body block.
fn strip_cfg_stmts(ast: &mut Ast, src: Src, cfg: &CfgSet, b: BlockId) {
    let blk = ast.block(b);
    let needs = ast.list(blk.stmts()).iter().any(|s| matches!(s, Stmt::Attrs(..)) || matches!(s, Stmt::Let(r) if !ast.row(*r).attrs().is_empty()));
    if !needs {
        return;
    }
    let mut out = Vec::with_capacity(blk.stmts().len());
    let mut kept_attrs = Vec::new();
    for s in ast.list(blk.stmts()) {
        match s {
            Stmt::Attrs(r) => {
                let row = ast.row(*r);
                if crate::cfg::active(src, ast.list(row.attrs()), cfg) {
                    out.push(Stmt::Expr(row.semi(), row.expr));
                    // the statement's attributes are kept for the lint passes (lint levels, and the
                    // fact that a value had attributes: `#[cfg(..)] { x }` is not an unused-braces case)
                    kept_attrs.push(*row);
                }
            }
            Stmt::Let(r) if { let attrs = ast.row(*r).attrs(); !attrs.is_empty() && !crate::cfg::active(src, ast.list(attrs), cfg) } => {}
            s => out.push(*s),
        }
    }
    let l = ast.push_list(out);
    ast.block_mut(b).set_stmts(l);
    if !kept_attrs.is_empty() { ast.cold_mut().stmt_attrs.extend_from_slice(&kept_attrs); }
}

/// Closures in an owner's expression ranges, including its lazily materialized body.
/// Other bodies appended to the file arena never contribute to this ordinal.
pub fn closure_exprs(prog: &Program, owner: DefId) -> Vec<u32> {
    let def = prog.def(owner);
    closure_exprs_at(prog, def.file, def.item)
}

/// `closure_exprs` of item `item` of file version `file`.
pub fn closure_exprs_at(prog: &Program, file: u32, item: ItemId) -> Vec<u32> {
    let f = &prog.files[file as usize];
    prog.item_expr_ranges(file, item).into_iter().flat_map(|(lo, hi)| lo..hi)
        .filter(|&i| matches!(f.ast.expr(crate::ast::ExprId(i)).kind(), crate::ast::ExprKind::Closure { .. } | crate::ast::ExprKind::Async(..))).collect()
}

/// Item def `item` in file version `file`: its item there, current or not. A commit moves the def
/// to the new version (retarget_file), and an older version keeps its own entries in `item_defs`,
/// so a closure of that version is counted among its owner's closures in the version it names.
/// None: the item is not in that version (added by a later edit). A closure def stands for the
/// item it is in.
pub fn item_in_version(prog: &Program, mut item: DefId, file: u32) -> Option<ItemId> {
    for _ in 0..64 {
        let def = prog.def(item);
        if def.kind != DefKind::Closure || def.parent == NO_DEF { break; }
        item = def.parent;
    }
    let def = prog.def(item);
    if def.file == file {
        return Some(def.item);
    }
    let n = prog.files.get(file as usize)?.ast.items.len() as u32;
    (0..n).find(|&i| prog.item_defs.get(&(file, i)) == Some(&item)).map(ItemId)
}

/// Closure names whose owner has no item in the closure's file version.
pub static STABLE_CLOSURE_NAME_FILE_MISSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// An owner-local closure ordinal; anonymous owners use a file-level fallback.
pub fn stable_closure_name(prog: &Program, file: u32, e: u32, owner: Option<DefId>) -> String {
    let Some(f) = prog.files.get(file as usize) else { return format!("{{closure@{}}}", e) };
    let path = owner.map(|d| hint_path(prog, d)).unwrap_or_default();
    // counted in the file version the closure names, as the cache's keys count it (closure_ordinal)
    let n = owner.and_then(|d| {
            let item = item_in_version(prog, d, file);
            if item.is_none() { STABLE_CLOSURE_NAME_FILE_MISSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
            item
        })
        .and_then(|i| closure_exprs_at(prog, file, i).iter().position(|&x| x == e))
        .unwrap_or_else(|| (0..e).filter(|&i| matches!(f.ast.exprs.get(i as usize).map(|x| x.kind()), Some(crate::ast::ExprKind::Closure { .. }))).count());
    if path.is_empty() {
        format!("{}::{{closure#{}}}", prog.file_paths.get(file as usize).map(|p| p.rsplit('/').next().unwrap_or(p)).unwrap_or("?"), n)
    } else {
        format!("{}::{{closure#{}}}", path, n)
    }
}

pub fn hint_path(prog: &Program, d: DefId) -> String {
    fn ty_text(f: &ParsedFile, t: crate::ast::TyId, depth: u32) -> String {
        if depth > 8 {
            return "_".to_string();
        }
        match f.ast.ty(t) {
            Ty::Path(p) => f.ast.segs(p.segs).iter().map(|s| f.seg_text(*s)).collect::<Vec<_>>().join("::"),
            Ty::Ref(m, _, x) => format!("&{}{}", if *m { "mut " } else { "" }, ty_text(f, *x, depth + 1)),
            Ty::Ptr(m, x) => format!("*{} {}", if *m { "mut" } else { "const" }, ty_text(f, *x, depth + 1)),
            Ty::Slice(x) => format!("[{}]", ty_text(f, *x, depth + 1)),
            Ty::Array(x, _) => format!("[{}; _]", ty_text(f, *x, depth + 1)),
            Ty::Paren(x) => ty_text(f, *x, depth + 1),
            Ty::Tuple(v) => format!("({})", f.ast.list(*v).iter().map(|x| ty_text(f, *x, depth + 1)).collect::<Vec<_>>().join(", ")),
            Ty::DynTrait(..) => "dyn".to_string(),
            _ => "_".to_string(),
        }
    }
    let mut parts = Vec::new();
    let mut cur = d;
    while cur != NO_DEF && parts.len() < 64 {
        let def = prog.def(cur);
        let mut name = prog.syms.str(def.name).to_string();
        if def.kind == DefKind::Impl {
            if let Some(f) = prog.files.get(def.file as usize) {
                if let Some(ImplItem { self_ty, trait_, .. }) = f.ast.as_impl(&f.ast.item(def.item).kind) {
                    name = match trait_.get() {
                        Some(t) => format!("<{} as {}>", ty_text(f, *self_ty, 0), f.ast.segs(t.segs).iter().map(|s| f.seg_text(*s)).collect::<Vec<_>>().join("::")),
                        None => format!("<{}>", ty_text(f, *self_ty, 0)),
                    };
                }
            }
        }
        parts.push(name);
        cur = def.parent;
    }
    parts.reverse();
    parts.join("::")
}

/// Files parsed ahead (preload.rs) that the loader parsed again (run.rs reports it).
pub static PARSE_AGAIN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A path's segments as (kind, symbol), `u32::MAX` for a name no file interned: held inline up
/// to four segments. Built afresh on each call: two string-table probes per segment cost less
/// than any memo of them (a per-occurrence one held 4M entries for a large app and cost 8% of the
/// body checks walking its chains).
pub struct PathSegs {
    len: usize,
    inline: [(SegKind, Sym); 4],
    spill: Vec<(SegKind, Sym)>,
}

impl std::ops::Deref for PathSegs {
    type Target = [(SegKind, Sym)];
    #[inline]
    fn deref(&self) -> &[(SegKind, Sym)] {
        if self.len > 4 { &self.spill } else { &self.inline[..self.len] }
    }
}

pub fn path_segs(prog: &Program, file: u32, p: &Path) -> PathSegs {
    let f = &prog.files[file as usize];
    let segs = f.ast.segs(p.segs);
    let mut out = PathSegs { len: segs.len(), inline: [(SegKind::Ident, u32::MAX); 4], spill: Vec::new() };
    if segs.len() > 4 { out.spill.reserve_exact(segs.len()); }
    for (i, s) in segs.iter().enumerate() {
        let t = f.seg_text(*s);
        let t = t.strip_prefix("r#").unwrap_or(t);
        let v = (f.ast.seg_kind(*s), prog.syms.get(t).unwrap_or(u32::MAX));
        if segs.len() <= 4 { out.inline[i] = v } else { out.spill.push(v) }
    }
    out
}

/// One lookup through glob imports (a fixpoint over glob cycles, see lookup_in_module_vis).
impl GlobQuery {
    fn resolve<T>(&mut self, mut lookup: impl FnMut(&mut Self) -> T) -> T {
        for pass in 0.. {
            self.memo.clear();
            self.uses.clear();
            self.hits.clear();
            let r = lookup(self);
            let stale = self.hits.iter().any(|(x, given)| self.memo.get(x).is_some_and(|(fin, _)| fin != given));
            if !stale || pass > self.prev.len() + 1 { return r; }
            self.prev = std::mem::take(&mut self.memo);
        }
        unreachable!()
    }
}

#[derive(Default)]
struct GlobQuery {
    /// bindings carry their written visibility (`pub(crate)`, `pub(super)`, ..) -- privacy checks
    precise: bool,
    /// The answer and whether it read a module still on the stack or missed a name, directly
    /// or through a previous answer. Such answers cannot enter the shared cache.
    memo: HashMap<u32, (Option<(DefId, BindVis)>, bool)>,
    /// the import uses each of `memo`'s answers went through: a second read of an answer records
    /// them too, so the uses a lookup through it keeps (`glob_cache`) are all its own, whatever
    /// the walk read before
    uses: HashMap<u32, Box<[MemoUse]>>,
    /// the previous pass's answers (what a module still being looked through answers)
    prev: HashMap<u32, (Option<(DefId, BindVis)>, bool)>,
    open: Vec<u32>,
    /// (module still being looked through, the answer it gave)
    hits: Vec<(u32, Option<(DefId, BindVis)>)>,
    /// Reads of a memo entry that depended on an open module or missed a name.
    taints: usize,
    /// a module whose globs' answers are kept, each glob's (`collected`, of the last pass): what
    /// they give the module within its own lookup (privacy.rs `glob_ambiguity_in`)
    collect: Option<u32>,
    collected: Vec<(DefId, Option<(DefId, BindVis)>)>,
}

/// A trait a module's scope binds: the trait, the binding's visibility and the binding's name
/// (None for an `as _` import, which no other binding shadows).
type TraitBinding = (DefId, BindVis, Option<Sym>);

/// One walk of trait bindings through glob imports (see GlobQuery).
#[derive(Default)]
struct TraitQuery {
    memo: HashMap<u32, std::sync::Arc<Vec<TraitBinding>>>,
    prev: HashMap<u32, std::sync::Arc<Vec<TraitBinding>>>,
    open: Vec<u32>,
    hits: Vec<(u32, std::sync::Arc<Vec<TraitBinding>>)>,
}

crate::memo_local! {
    /// (skipped module, name) pairs a lookup on this thread missed since the last take_missing.
    static MISSING: std::cell::RefCell<Vec<(u32, String)>>;
}
thread_local! {
    /// The latest missing_mark: a note is deduplicated only against the notes from there on,
    /// so the notes since any open mark hold every miss of its lookups, also one this thread
    /// noted before the mark (an earlier lookup of the same name).
    static MISSING_FROM: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
crate::memo_local! {
    /// The notes of MISSING[from..] as a set (push_missing's dedup), valid for (generation,
    /// from, len); a body's bound-variable walk notes thousands of misses in one window, and
    /// a scan of the window per note made that quadratic.
    static MISSING_SEEN: std::cell::RefCell<(u64, usize, usize, std::collections::HashSet<(u32, String)>)>;
}
thread_local! {
    /// bumped whenever MISSING is replaced (save, restore, take)
    static MISSING_GEN: std::cell::Cell<u64> = const { std::cell::Cell::new(1) };
}

thread_local! {
    /// The misses noted on this thread, also those MISSING had already.
    static MISSES_NOTED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
fn misses_noted() -> u64 { MISSES_NOTED.with(|n| n.get()) }

thread_local! {
    /// The misses noted since the innermost `keep_misses` of this thread began, each once.
    static KEPT_MISSES: std::cell::RefCell<MemoMisses> = const { std::cell::RefCell::new(None) };
    static KEEPING_MISSES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` and returns the misses noted meanwhile, also those this thread had noted before.
fn keep_misses<R>(f: impl FnOnce() -> R) -> (R, MemoMisses) {
    /// The enclosing lookup's misses, put back on return and on unwind.
    struct Restore(MemoMisses, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            swap_kept_misses(self.0.take());
            KEEPING_MISSES.with(|k| k.set(self.1));
        }
    }
    let mut outer = Restore(swap_kept_misses(None), KEEPING_MISSES.with(|k| k.replace(true)));
    let r = f();
    let kept = swap_kept_misses(None);
    if let (true, Some(kept)) = (outer.1, &kept) { for (w, name) in &**kept { keep_miss(&mut outer.0, *w, name); } }
    (r, kept)
}

/// (try_with: see `note_missing`)
fn swap_kept_misses(kept: MemoMisses) -> MemoMisses { KEPT_MISSES.try_with(|k| k.replace(kept)).unwrap_or_default() }

fn keep_miss(kept: &mut MemoMisses, w: u32, name: &str) {
    if !kept.as_ref().is_some_and(|k| k.iter().any(|(x, n)| *x == w && n == name)) { kept.get_or_insert_default().push((w, name.to_owned())); }
}

fn bump_missing_gen() { let _ = MISSING_GEN.try_with(|g| g.set(g.get() + 1)); }

fn push_missing(m: &mut Vec<(u32, String)>, w: u32, name: &str) {
    MISSES_NOTED.with(|n| n.set(n.get() + 1));
    if KEEPING_MISSES.with(|k| k.get()) { let _ = KEPT_MISSES.try_with(|k| keep_miss(&mut k.borrow_mut(), w, name)); }
    let from = MISSING_FROM.try_with(|f| f.get()).unwrap_or(0).min(m.len());
    let gen = MISSING_GEN.try_with(|g| g.get()).unwrap_or(0);
    let pushed = MISSING_SEEN.try_with(|seen| {
        let mut seen = seen.borrow_mut();
        if seen.0 != gen || seen.1 != from || seen.2 != m.len() {
            seen.3.clear();
            for n in &m[from..] { seen.3.insert(n.clone()); }
            seen.0 = gen; seen.1 = from;
        }
        let key = (w, name.to_owned());
        if seen.3.contains(&key) { seen.2 = m.len(); return false; }
        m.push(key.clone());
        seen.3.insert(key);
        seen.2 = m.len();
        true
    });
    if pushed.is_err() && !m[from..].iter().any(|(x, n)| *x == w && n == name) { m.push((w, name.to_owned())); }
}

/// Signature collection runs on several threads: while it runs, misses are also gathered here.
static COLLECTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static COLLECT_MISSES: relax_session::sync::Mutex<Vec<(u32, String)>> = relax_session::sync::Mutex::new(Vec::new());

/// Start gathering the misses of a signature collection (any thread).
pub fn collect_misses_begin() {
    COLLECT_MISSES.lock().unwrap_or_else(|e| e.into_inner()).clear();
    COLLECTING.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// The (skipped module, name) misses since collect_misses_begin; stops gathering.
pub fn collect_misses_take() -> Vec<(u32, String)> {
    COLLECTING.store(false, std::sync::atomic::Ordering::SeqCst);
    std::mem::take(&mut *COLLECT_MISSES.lock().unwrap_or_else(|e| e.into_inner()))
}

/// This thread's miss notes so far (missing_confirm's / missing_since's mark).
pub fn missing_mark() -> usize {
    let n = MISSING.try_with(|m| m.borrow().len()).unwrap_or(0);
    let _ = MISSING_FROM.try_with(|f| f.set(n));
    n
}

/// A resolution that began at `mark` failed for good (a signature's type not found): its misses
/// are a collection's to load (only those: other misses may resolve some other way).
pub fn missing_confirm(mark: usize) {
    if !COLLECTING.load(std::sync::atomic::Ordering::Relaxed) { return; }
    let notes: Vec<(u32, String)> = MISSING.try_with(|m| m.borrow().get(mark..).map(<[_]>::to_vec).unwrap_or_default()).unwrap_or_default();
    let mut g = COLLECT_MISSES.lock().unwrap_or_else(|e| e.into_inner());
    for n in notes { if !g.contains(&n) { g.push(n); } }
}

fn note_missing(waits: &[u32], name: &str) {
    if matches!(name, "crate" | "self" | "super" | "Self") { return; }
    // try_with: a thread's TLS destructors can run compiled code (and lookups)
    let _ = MISSING.try_with(|m| {
        let mut m = m.borrow_mut();
        for &w in waits { push_missing(&mut m, w, name); }
    });
}

/// This thread's miss notes since `mark` (missing_mark), left in place.
pub fn missing_since(mark: usize) -> Vec<(u32, String)> {
    MISSING.try_with(|m| m.borrow().get(mark..).map(<[_]>::to_vec).unwrap_or_default()).unwrap_or_default()
}

/// Notes misses recorded earlier (a cached result's) as this thread's own: a build reading a
/// cached type-check failure fails for the same skipped modules as the run that computed it.
pub fn note_misses(misses: &[(u32, String)]) {
    let _ = MISSING.try_with(|m| {
        let mut m = m.borrow_mut();
        for (w, name) in misses { push_missing(&mut m, *w, name); }
    });
}

/// This thread's miss notes and dedup window, taken (cleared) for a nested build to start
/// clean; missing_restore puts them back when it ends, so the enclosing work keeps its notes.
pub fn missing_save() -> (Vec<(u32, String)>, usize) {
    let from = MISSING_FROM.try_with(|f| f.replace(0)).unwrap_or(0);
    bump_missing_gen();
    (MISSING.try_with(|m| std::mem::take(&mut *m.borrow_mut())).unwrap_or_default(), from)
}

pub fn missing_restore(saved: (Vec<(u32, String)>, usize)) {
    let _ = MISSING_FROM.try_with(|f| f.set(saved.1));
    bump_missing_gen();
    let _ = MISSING.try_with(|m| *m.borrow_mut() = saved.0);
}

/// The (skipped module, name) misses of this thread's lookups (cleared).
pub fn take_missing() -> Vec<(u32, String)> {
    let _ = MISSING_FROM.try_with(|f| f.set(0));
    bump_missing_gen();
    MISSING.try_with(|m| std::mem::take(&mut *m.borrow_mut())).unwrap_or_default()
}

#[cfg(test)]
mod symbol_storage_tests {
    use super::*;
    use std::sync::{Barrier, OnceLock};

    #[test]
    fn primitive_symbols_match_their_declarations() {
        let mut p = Program::new(&std::sync::Arc::new(crate::Session::default()));
        for (name, prim) in PRIMS {
            let sym = p.syms.get(name).unwrap();
            let (def, kind) = p.primitive(sym).unwrap();
            assert_eq!(kind, prim);
            assert_eq!(p.def(def).name, sym);
            assert_eq!(p.def(def).kind, DefKind::Prim(prim));
        }
        let next = p.syms.intern("user_type");
        for name in [p.syms.get("std").unwrap(), next, p.syms.intern_late("late"), Sym::MAX] {
            assert!(p.primitive(name).is_none());
        }
    }

    #[test]
    fn same_bytes_sees_every_length_and_position() {
        let text: Vec<u8> = (0..41).map(|i| i * 5 + 1).collect();
        for n in 0..text.len() {
            // (offset by one: the words are read unaligned)
            let (a, mut b) = (&text[1..][..n], text[1..][..n].to_vec());
            assert!(same_bytes(a, &b));
            assert!(!same_bytes(a, &text[..n + 1]) && !same_bytes(&text[..n + 1], a));
            for i in 0..n {
                b[i] ^= 0x80;
                assert!(!same_bytes(a, &b), "length {n}, byte {i}");
                b[i] ^= 0x80;
            }
        }
    }

    /// Ids are first-use order through growth, whatever the table finds on the way: names that
    /// share a home slot and tag, and names that share a full hash.
    #[test]
    fn interner_ids_match_a_plain_map() {
        let mut names: Vec<String> = ["", "\0", "\0\0", "a", "abc", "abcd", "abcdefg", "abcdefgh", "abcdefghi",
            "abcdefghijklmnop", "abcdefghijklmnopq", "λ", "λ界"].map(String::from).to_vec();
        for i in 0..20_000 {
            names.push(format!("{}{i}", ["", "n", "field_", "a_much_longer_identifier_name_"][i % 4]));
        }
        names.push("long".repeat(5_000));
        let (mut syms, mut want) = (Interner::default(), std::collections::HashMap::new());
        for name in names.iter().chain(names.iter().rev()) {
            let next = want.len() as Sym;
            let id = *want.entry(name.as_str()).or_insert(next);
            assert_eq!((syms.intern(name), syms.intern_bytes(name.as_bytes()), syms.get(name)), (id, id, Some(id)));
        }
        assert_eq!(syms.len(), want.len());
        for (name, id) in want { assert_eq!(syms.str(id), name); }
    }

    #[test]
    fn interner_flat_roundtrip_and_zero_copy_image() {
        // The store normally owns aligned bytes for the lifetime of a Reader.
        static IMAGES: [OnceLock<Vec<u64>>; 4] = [const { OnceLock::new() }; 4];
        fn restore(syms: &Interner, slot: usize) -> Interner {
            let mut writer = crate::image::Writer::default();
            syms.write_image(&mut writer, 3);
            if syms.image.is_none() || syms.flat.len() == 0 {
                assert_eq!(writer.owned_len(), 0, "flat or mapped sections were copied");
            }
            let bytes = writer.finish();
            let words = IMAGES[slot].get_or_init(|| bytes.chunks_exact(8)
                .map(|w| u64::from_ne_bytes(w.try_into().unwrap())).collect());
            // u64 has no padding; the aligned words contain exactly the finished image.
            let mapped = unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), words.len() * 8) };
            assert_eq!(mapped, bytes);
            let image = crate::image::Reader::new(mapped).unwrap();
            Interner::from_image(&image, 0, 3).unwrap()
        }
        let mut syms = Interner::default();
        let names: Vec<_> = (0..5_000).map(|i| match i {
            0 => String::new(),
            1 => "\0".to_owned(), // Same full FxHash as the empty string.
            2 => "λ界".to_owned(),
            _ => format!("name{i}"),
        }).collect();
        assert_eq!(sym_hash(&names[0]), sym_hash(&names[1]));
        for (slot, n) in [0, 1, 5_000].into_iter().enumerate() {
            for (i, name) in names.iter().enumerate().take(n).skip(syms.len()) {
                assert_eq!(syms.intern(name), i as Sym);
            }
            let mut back = restore(&syms, slot);
            assert_eq!(back.len(), n);
            for (i, name) in names[..n].iter().enumerate() {
                assert_eq!((back.get(name), back.str(i as Sym)), (Some(i as Sym), name.as_str()));
                assert_eq!(back.intern_bytes(name.as_bytes()), i as Sym);
            }
            assert_eq!(back.get("suffix"), None);
            if n == names.len() {
                let mut mapped = crate::image::Writer::default();
                back.write_image(&mut mapped, 3);
                assert_eq!(mapped.into_owned(&|| false).unwrap().owned_len(), 0, "frozen mapped image copied");
                assert_eq!(back.intern("λ界"), 2);
                assert_eq!(back.intern("suffix"), n as Sym);
                let merged = restore(&back, 3);
                assert_eq!(back.intern_bytes(&[0xff]), back.intern("?"));
                assert_eq!(back.intern_bytes("界λ".as_bytes()), back.intern("界λ"));
                for (i, name) in names.iter().map(String::as_str).chain(["suffix"]).enumerate() {
                    assert_eq!((merged.get(name), merged.str(i as Sym)), (Some(i as Sym), name));
                }
            }
        }
    }

    #[test]
    fn interner_late_lockfree_concurrent_and_no_leak() {
        use crate::zone_alloc;
        use std::sync::mpsc;

        let mut syms = Interner::default();
        syms.intern("loaded");
        let names: Vec<_> = (0..2_000).map(|i| {
            if i == 31 { "界".repeat(22_000) } else { format!("late_λ_{i:048}") }
        }).collect();
        let syms = &syms;
        let start = Barrier::new(12);
        std::thread::scope(|scope| {
            let mut senders = Vec::new();
            for _ in 0..4 {
                let (tx, rx) = mpsc::channel::<(usize, Sym)>();
                senders.push(tx);
                let (start, names) = (&start, &names);
                scope.spawn(move || {
                    start.wait();
                    for (i, id) in rx {
                        assert_eq!(syms.str(id), names[i]);
                        assert_eq!(syms.get(&names[i]), Some(id), "same name across writers and resizes");
                    }
                });
            }
            for w in 0..8 {
                let (start, names, tx) = (&start, &names, senders[w % 4].clone());
                scope.spawn(move || {
                    start.wait();
                    let _compiler = zone_alloc::compiler();
                    let mut batch = Vec::with_capacity(64);
                    for lo in (0..names.len()).step_by(64) {
                        {
                            let _job = zone_alloc::job("late-symbols", true);
                            for i in lo..(lo + 64).min(names.len()) {
                                if i % 8 == w || (i + 1) % 8 == w {
                                    batch.push((i, syms.intern_late(&names[i])));
                                }
                            }
                        }
                        for row in batch.drain(..) { tx.send(row).unwrap(); }
                    }
                });
            }
        });
        assert_eq!(syms.late_len(), names.len());
        assert_eq!(syms.intern_late("loaded"), 0);
        for (i, name) in syms.late_names().enumerate() {
            assert_eq!(syms.get(name), Some(LATE_SYM + i as Sym));
        }

        let w = syms.late.writer.lock().unwrap();
        assert!(w.byte_chunks.len() > 1 && w.retired_tables.len() > 1);
        let kept = |p| assert!(!zone_alloc::burst_owns(p) && !zone_alloc::compiler_owns(p));
        kept(w.byte_chunks.as_ptr().cast());
        for chunk in &w.byte_chunks { kept(chunk.as_ptr().cast()); }
        for span in syms.late.entries.iter() { kept(std::ptr::from_ref(span).cast()); kept(span.ptr); }
        kept(w.retired_tables.as_ptr().cast());
        for ptr in w.retired_tables.iter().copied().chain([syms.late.table.load(Ordering::Acquire)]) {
            kept(ptr.cast());
            kept(unsafe { &*ptr }.slots.as_ptr().cast());
        }
    }

    #[test]
    fn sym_map_small_to_large_transition_and_eq() {
        let mut map = SymMap::default();
        assert_eq!(map.heap_bytes(), 0);
        for i in 0..8 { assert_eq!(map.insert(i, DefId(i + 10)), None); }
        assert_eq!(map.insert(3, DefId(33)), Some(DefId(13)));
        assert!(matches!(map.0.as_deref(), Some(SymMapInner::Small { len: 8, .. })));
        map.insert(8, DefId(18));
        assert!(matches!(map.0.as_deref(), Some(SymMapInner::Large(_))));
        for i in 0..9 { assert_eq!(map[&i], DefId(if i == 3 { 33 } else { i + 10 })); }
        for i in 4..9 { assert_eq!(map.remove(&i), Some(DefId(i + 10))); }
        let mut small = SymMap::default();
        for i in (0..4).rev() { small.insert(i, map[&i]); }
        assert_eq!(small, map);
        for i in [1, 0, 2, 3] { assert_eq!(small.remove(&i), map.remove(&i)); }
        assert!(small.0.is_none() && map.0.is_none());
    }
}

#[cfg(test)]
mod std_wait_tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// The world's wait for a std parse the program's load has not shared yet: while the loads
    /// take steps, however slowly (here one per interval, the slowest that moves), it goes on
    /// through several of its intervals and ends when the load ends its sharing (the world parses
    /// alone, nothing said); loads that take no step for the interval are a stall, and the wait
    /// ends there (the cycle guard, which says so). The load's steps come with the wait's looks,
    /// not from a thread's clock: a thread that stepped every 1 ms went 100 ms without the CPU
    /// on a full box, and its wait called it a stall (11-24).
    #[test]
    fn a_slow_load_that_moves_is_waited_for_and_a_still_one_is_a_stall() {
        let path = "/relax-std-wait-test/core/lib.rs";
        let stall = Duration::from_millis(100);
        share_std_begin();
        let (looked, look) = std::sync::mpsc::channel::<()>();
        let mut looks = 0u64;
        let t = Instant::now();
        let moving = std::thread::scope(|s| {
            // the load ends its sharing once the wait has read its steps as it began and at the
            // end of 4 intervals
            s.spawn(move || {
                for _ in 0..5 {
                    if look.recv().is_err() { break; }
                }
                share_std_end();
            });
            // each look at an interval's end sees a step taken since the last
            let r = shared_std_wait_on(path, || { looks += 1; let _ = looked.send(()); looks }, stall);
            drop(looked);
            r
        });
        assert!(matches!(moving, StdWait::Alone), "a load that moves is waited for, then the world parses alone");
        assert!(looks >= 5 && t.elapsed() >= 4 * stall, "through several intervals: {looks} looks in {:?}", t.elapsed());
        share_std_begin();
        let t = Instant::now();
        let still = shared_std_wait_on(path, || 0, stall);
        share_std_end();
        drop_shared_std();
        assert!(matches!(still, StdWait::Stalled), "no step for the interval is a stall");
        assert!(t.elapsed() >= stall, "it waits the interval out first: {:?}", t.elapsed());
    }
}

#[cfg(test)]
mod missing_tests {
    use super::*;

    /// A lookup after a mark that misses a name this thread already missed before the mark
    /// still shows in the notes since the mark (missing_confirm / a failed type check's
    /// Body::deferred_misses); a nested build's save/restore keeps the enclosing notes.
    #[test]
    fn notes_since_a_mark_hold_repeated_misses_and_survive_a_nested_build() {
        let _ = take_missing();
        note_missing(&[3], "Foo");
        let mark = missing_mark();
        note_missing(&[3], "Foo");
        note_missing(&[3], "Foo");
        assert_eq!(missing_since(mark), vec![(3, "Foo".to_string())]);
        let saved = missing_save();
        assert!(missing_since(0).is_empty());
        note_missing(&[4], "Bar");
        assert_eq!(take_missing(), vec![(4, "Bar".to_string())]);
        missing_restore(saved);
        note_misses(&[(3, "Foo".to_string())]);
        assert_eq!(missing_since(mark), vec![(3, "Foo".to_string())]);
        assert_eq!(take_missing().len(), 2);
    }

    /// Items looked up ahead on a thread that has notes of its own (a refused pool task runs on the
    /// thread waiting for it) leave those as they were, also when they unwind.
    #[test]
    fn looking_ahead_leaves_the_threads_own_notes() {
        let _ = take_missing();
        note_missing(&[1], "Early");
        let mark = missing_mark();
        note_missing(&[3], "Foo");
        let own = (0, "Own".to_string());
        let ((), uses) = capture_import_uses(|| {
            record_import_use(|u| u.glob.push((0, DefId(0))));
            look_ahead(false, || {
                assert!(missing_since(0).is_empty());
                note_missing(&[3], "Foo");
                record_import_use(|u| u.glob.push((7, DefId(7))));
                let notes = ahead_notes().unwrap();
                assert_eq!((notes.uses.glob, notes.misses), (vec![(7, DefId(7))], vec![(3, "Foo".to_string())]));
                meet_glob_cycle();
                assert!(!lookups_publish() && ahead_notes().is_none() && lookups_publish());
            });
            let panic = std::panic::catch_unwind(|| look_ahead(true, || {
                note_missing(&[own.0], &own.1);
                record_import_use(|u| u.glob.push((8, DefId(8))));
                meet_glob_cycle();
                std::panic::resume_unwind(Box::new(()));
            }));
            assert!(panic.is_err() && !quiet_lookups() && lookups_publish());
        });
        assert_eq!(uses.glob, [(0, DefId(0))]);
        note_missing(&[3], "Foo");
        assert_eq!(missing_since(mark), [(3, "Foo".to_string())]);
        assert_eq!(take_missing().len(), 2);
    }
}

#[cfg(test)]
mod deferred_load_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn a_late_macro_block_is_not_a_new_version_of_its_source() {
        let sess = Arc::new(crate::Session::default());
        let mut prog = Program::new(&sess);
        let path = "authored.rs";
        // The invocation becomes resolvable only after a macro defines its macro.
        let src = r#"#![no_std]
            pub struct Keep;
            crate::later!();
            macro_rules! emit {
                ($name:ident) => {
                    #[macro_export] macro_rules! $name {
                        () => { static ITEM: () = { fn nested() {} }; };
                    }
                };
            }
            emit!(later);
        "#;
        prog.sources = Arc::new(prog.sources.overlay(path, Arc::from(src.as_bytes())));
        let k = prog.load_crate("app", path, 2021, CfgSet::host(&sess, &[]), vec![]).unwrap();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        assert!(prog.mods.iter().any(|m| prog.front_macro_fragments.contains(&(m.file as usize))));
        let file = prog.mods[prog.crates[k as usize].root_mod as usize].file;
        assert_eq!(prog.current_source_module_files(|_| true)[path], [file]);
    }

    #[test]
    fn eager_fn_body_and_const_body_ranges_do_not_open_lazy_part() {
        let sess = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&sess, &[]);
        let mut prog = Program::new(&sess);
        let root = "lazy_body_root.rs";
        prog.sources = Arc::new(prog.sources.overlay(root, Arc::from(&b"#![no_std]"[..])));
        let krate = prog.load_crate("test", root, 2021, cfg.clone(), vec![]).unwrap();
        let path = "lazy_body_fixture.rs";
        let src = "pub const C: u32 = 1 + 2;
            pub fn eager() -> u32 { fn inner() -> u32 { 7 } inner() }
            pub trait T { fn req(&self); }
            pub fn lazy_fn() -> u32 { let x = 1; x + 2 }";
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
        let scope = crate::macros::MacroScope::new(prog.macros.clone());
        let (mut pf, _) = crate::parser::parse_owned_ctx(&sess, src.as_bytes().to_vec(), None, 2021, Some(scope), "test", Some(ctx), true).unwrap();
        prepare_file(&mut pf, &cfg);
        let file = prog.add_generated_file(path, pf, krate, prog.crates[krate as usize].root_mod).unwrap();
        let pf = &prog.files[file as usize];
        let item = |name: &str| ItemId(pf.ast.items.iter().position(|it| pf.bytes(it.name.lo, it.name.hi) == name.as_bytes()).unwrap() as u32);
        let (eager, c, req, lazy_fn) = (item("eager"), item("C"), item("req"), item("lazy_fn"));
        assert!(pf.lazy.is_some() && pf.part.get().is_none());
        assert!(matches!(pf.ast.item(eager).kind, ItemKind::Fn(_, b, _) if b.is_some()));
        assert!(matches!(pf.ast.item(lazy_fn).kind, ItemKind::Fn(sig, b, _) if b.is_none() && pf.ast.fn_sig(sig).lazy_body.is_some()));
        assert!(prog.fn_body(file, eager).unwrap().is_some());
        assert!(pf.part.get().is_none(), "eager body opened the lazy part");
        for id in [eager, c] {
            assert_eq!(prog.body_ranges(file, id).unwrap(), (pf.ast.item(id).ranges, None));
            assert!(pf.part.get().is_none(), "eager declaration ranges opened the lazy part");
        }
        assert!(prog.fn_body(file, req).unwrap().is_none());
        assert!(pf.part.get().is_none(), "required method opened the lazy part");
        assert_eq!(prog.body_ranges(file, req).unwrap(), (pf.ast.item(req).ranges, None));
        assert!(pf.part.get().is_none(), "required method ranges opened the lazy part");
        assert!(prog.fn_body(file, lazy_fn).unwrap().is_some());
        assert!(pf.part.get().is_some(), "demanding a skipped body opens the lazy part");
    }

    /// A file parsed ahead keeps its parse when a crate it does not import from binds another name
    /// as `derive`, and is parsed again when its glob import reaches such a binding.
    #[test]
    fn a_later_rename_to_derive_ends_only_the_parses_that_see_it() {
        // (a process of its own: any other test's load replaces the registered proc macros)
        const CHILD: &str = "RELAX_TEST_DERIVE_RENAME";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "program::deferred_load_tests::a_later_rename_to_derive_ends_only_the_parses_that_see_it", "--nocapture", "--test-threads=1"])
                .env(CHILD, "1").output().unwrap();
            assert!(out.status.success(), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            return;
        }
        use crate::macro_reg::{Entry, Kind, Reg, UnitInfo, REG};
        use crate::macros::{CrateMods, MacroScope, MacroTable, UseItem, UseVis};
        let unit = UnitInfo { name: "pm".into(), src_path: "pm.rs".into(), edition: 2021, features: Vec::new(), deps: Vec::new(),
            proc_macro: true, harness: false, registry: false, cfgs: Vec::new(), env: Vec::new() };
        let remake = Entry { unit: 0, fname: "remake".into(), kind: Kind::Attr };
        REG.with(|r| *r.borrow_mut() = Some(Reg { units: vec![unit], macros: vec![("remake".into(), remake)], ..Default::default() }));

        let sess = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&sess, &[]);
        let mut prog = Program::new(&sess);
        prog.preload(Vec::new());
        // `name`, with its dependency and, if `bind`, `pub use pm::remake as <bind>`.
        let add = |table: &mut Arc<MacroTable>, name: &str, dep: &str, bind: Option<&str>| {
            let uses = bind.map(|b| UseItem { module: name.into(), path: vec!["pm".into(), "remake".into()], bind: Some(b.into()), vis: UseVis::Pub });
            Arc::make_mut(table).add_crate(name.into(), Arc::new(CrateMods {
                root: name.into(), src: format!("{name}.rs"), mods: [name.to_string()].into_iter().collect(),
                externs: [(dep.to_string(), dep.to_string())].into_iter().collect(),
                renames: bind.map(str::to_string).into_iter().collect(),
                uses: Arc::new([(name.to_string(), uses.into_iter().collect())].into_iter().collect()), ..Default::default()
            }));
        };
        let parse = |src: &str, scope: MacroScope| {
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("app", "app.rs", "app", &cfg));
            let (pf, used) = crate::parser::parse_owned_ctx(&sess, src.as_bytes().to_vec(), None, 2021, Some(scope), "app", Some(ctx), false).unwrap();
            (pf.ast.items.iter().any(|it| matches!(it.kind, ItemKind::Struct(..))), used.unwrap())
        };
        let mut before = prog.macros.clone();
        add(&mut before, "app", "dep", None);
        let glob = "use dep::*; #[derive(Clone)] pub struct A;";
        let (_, used) = parse(glob, MacroScope::ahead(before.clone()));
        let holds = |table: &Arc<MacroTable>| used.replays(table, "app", "app.rs") && used.asks_hold(table, "app", "app.rs", &mut Default::default());

        let mut unrelated = before.clone();
        add(&mut unrelated, "pm", "std", None);
        add(&mut unrelated, "other", "pm", Some("derive"));
        add(&mut unrelated, "dep", "pm", Some("rebuild"));
        assert!(unrelated.renames.contains("derive") && holds(&unrelated));

        let mut seen = unrelated.clone();
        add(&mut seen, "dep", "pm", Some("derive"));
        assert!(!holds(&seen), "`use dep::*` now reaches an attribute macro named `derive`");

        // By name it replaces the item (here with the error that no host runs it). Through a glob
        // rustc calls it ambiguous with the prelude's, and the built-in stays.
        assert!(!parse("use dep::derive; #[derive(Clone)] pub struct A;", MacroScope::new(seen.clone())).0);
        assert!(parse(glob, MacroScope::new(seen)).0);
    }

    #[test]
    fn load_file_drops_retried_derive_failures_and_commits_accepted_ones() {
        let retry = crate::macro_reg::FailurePath("derive_load_retry.rs");
        let accepted = crate::macro_reg::FailurePath("derive_load_accepted.rs");
        let retry_src = "pub fn f() -> crate::late_ty!() { 0 }\n#[derive(__Slice2RetryDerive)] pub struct S { x: u32 }\n#[macro_export] macro_rules! late_ty { () => { u32 }; }\n";
        let accepted_src = "#[derive(__Slice2AcceptedDerive)] pub struct Accepted { x: u32 }\n";
        let sess = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&sess, &[]);
        let test_cfg = cfg.holds("test");
        let mut prog = Program::new(&sess);
        prog.sources = Arc::new(prog.sources.overlay(retry.0, Arc::from(retry_src.as_bytes()))
            .overlay(accepted.0, Arc::from(accepted_src.as_bytes())));
        prog.cur_mod_path = "test".into();
        prog.crates.push(CrateInfo {
            name: prog.syms.intern("test"), root_mod: 0, edition: 2021, recursion_limit: 128,
            deps: Vec::new(), cfg, proc_macro: false, is_bin: false, harness: false, validate: false,
            rustc_laid: false, relaxed: Default::default(), export_opt_level: Default::default(),
            features: Default::default(), impl_view: Default::default(), root_path: retry.0.into(),
            context: crate::source_context::Context::new(retry.0, prog.sources.clone(), &sess), env: None,
        });
        Arc::make_mut(&mut prog.macros).add_crate("test".into(), Arc::new(crate::macros::CrateMods {
            root: "test".into(), src: retry.0.into(), ..Default::default()
        }));

        let lo = retry_src.find("#[derive").unwrap();
        let hi = lo + retry_src[lo..].find('\n').unwrap();
        let _retry_guard = crate::builtins::seed_pre_derive_failure(retry.0, test_cfg, lo as u32, hi as u32,
            "__Slice2RetryDerive", "stale_first_pass");
        let id = prog.load_file(retry.0, 2021, 0).unwrap();
        assert!(!crate::builtins::has_pre_derive_entries(retry.0), "first parse missed its seeded entry");
        assert!(!prog.files[id as usize].ast.tys.iter().any(|ty| matches!(ty, Ty::Mac(_))),
            "the retry must resolve the type macro exported later in the file");
        assert!(retry.messages().is_empty(), "the loader published the discarded parse's failure");

        let name = "__Slice2AcceptedDerive";
        let _accepted_guard = crate::builtins::seed_pre_derive_failure(accepted.0, test_cfg, 0,
            accepted_src.trim_end().len() as u32, name, "accepted_err");
        prog.load_file(accepted.0, 2021, 0).unwrap();
        assert_eq!(accepted.messages(), [format!("{}: derive({name}) failed: accepted_err", accepted.0)]);
    }

    // Run the original full import/defer fixpoint on the same publication order.
    // This also compares intermediate waits, before all skipped files are loaded.
    fn full_load(p: &mut Program, m: u32) {
        let (path, dir, mod_rs) = p.skipped_files.remove(&m).unwrap();
        p.imports_done = false;
        let krate = p.mods[m as usize].krate;
        p.cur_mod_path = p.def_path(p.mods[m as usize].def);
        let f = p.load_file(&path, 2021, krate).unwrap();
        p.set_mod_file(m, f);
        let items = p.files[f as usize].ast.root_items.clone();
        p.collect_items(f, &items, m, &dir, mod_rs).unwrap();
        p.resolve_imports_passes(0);
        let pending = (0..p.imports.len()).filter(|&i| !p.imports[i].done).collect::<Vec<_>>();
        p.deferred_imports.clear();
        p.defer_skipped_imports(1, &pending);
        p.scope_cache.clear();
        p.glob_cache.clear();
        p.trait_bind_cache.clear();
        p.trait_scope.clear();
        p.imports_done = true;
    }

    fn module(p: &Program, name: &str) -> u32 {
        (0..p.mods.len() as u32).find(|&m| p.def_path(p.mods[m as usize].def) == name).unwrap()
    }

    fn lookups(p: &Program, names: &[String]) -> std::collections::BTreeMap<String, Vec<String>> {
        let mut out = std::collections::BTreeMap::new();
        for m in 0..p.mods.len() as u32 {
            let mut values = Vec::new();
            for name in names {
                let sym = p.syms.intern_late(name);
                for ty in [false, true] {
                    for result in [p.lookup_in_module(m, sym, ty, &mut Vec::new()), p.lookup_in_scope(m, sym, ty)] {
                        values.push(result.map_or_else(|| "-".into(), |d| format!("{}:{:?}", p.def_path(d), p.def(d).kind)));
                    }
                }
            }
            let mut traits = p.traits_in_scope(m).iter().map(|&d| p.def_path(d)).collect::<Vec<_>>();
            traits.sort();
            values.extend(traits);
            out.insert(p.def_path(p.mods[m as usize].def), values);
        }
        out
    }

    #[test]
    fn incremental_load_matches_full_resolution() {
        const SKIP: &str = "load_late.rs,load_other.rs,load_unrelated.rs,load_nested.rs,load_empty.rs";
        if std::env::var("RELAX_LAZY_DEFER").as_deref() != Ok(SKIP) {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "program::deferred_load_tests::incremental_load_matches_full_resolution",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("RELAX_LAZY_DEFER", SKIP)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            return;
        }
        let dir = std::env::temp_dir().join(format!("relax-front-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname=\"load_test\"\nversion=\"0.1.0\"\nedition=\"2021\"\n[lib]\npath=\"lib.rs\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("lib.rs"),
            r#"
            #[path = "load_late.rs"] pub mod late;
            #[path = "load_other.rs"] pub mod other;
            #[path = "load_unrelated.rs"] pub mod unrelated;
            #[path = "load_empty.rs"] pub mod empty;
            pub mod fallback { pub fn Pick() {} pub trait Shared {} pub trait Stable {} pub struct Hit; }
            pub mod exporter { pub use crate::late::{Pick, Shared}; pub use crate::fallback::*; pub use crate::late::*; }
            pub mod consumer { pub use crate::exporter::*; pub use crate::cycle::*; }
            pub mod cycle { pub use crate::consumer::*; }
            pub mod renamed { pub use crate::late::Missing as Alias; pub use crate::exporter::Pick; }
            pub mod chain { pub use crate::renamed::{Alias, Pick}; }
            pub mod prefix { pub use crate::late::inner::Thing; }
            pub mod pending_glob { pub use crate::late::inner::*; }
            pub mod new_glob { pub use crate::late::inner::*; pub use crate::fallback::*; }
            pub mod isolated { pub use crate::fallback::*; }
            pub mod waiting { pub use crate::unrelated::Unrelated; }
            pub mod prelude { pub use crate::late::*; }
            // `through` waits for `late` (the single import `shadow::shade` shadows the glob's)
            pub mod fallback2 { pub mod shade { pub struct Lamp; } }
            pub mod shadow { pub use crate::fallback2::*; pub use crate::late::shade; }
            pub mod through { pub use crate::shadow::shade::Lamp; }
            // `Shy` is the crate's until `late` loads, then `tight`'s own
            pub mod shy { pub(in crate::pending_glob::tight) struct Shy; }
            pub mod sees { pub use crate::shy::*; }
            pub fn main() {}
        "#,
        )
        .unwrap();
        std::fs::write(
            dir.join("load_late.rs"),
            r#"
            pub struct Pick { pub value: u32 }
            pub struct Missing;
            pub trait Added {}
            pub trait Shared {}
            pub use crate::other::Next;
            pub mod inner { pub struct Thing; pub use crate::other::After; pub mod tight {} }
            pub mod shade { pub struct Lamp; }
            #[path = "load_nested.rs"] pub mod nested;
        "#,
        )
        .unwrap();
        std::fs::write(dir.join("load_other.rs"), "pub struct Next; pub trait After {}").unwrap();
        std::fs::write(dir.join("load_unrelated.rs"), "pub struct Unrelated;").unwrap();
        std::fs::write(dir.join("load_nested.rs"), "pub trait Deep {}").unwrap();
        std::fs::write(dir.join("load_empty.rs"), "").unwrap();
        let root = dir.join("lib.rs").to_string_lossy().into_owned();
        let load = |lazy| {
            let mut session = crate::Session::default();
            session.options.rs_lazy = lazy;
            let session = Arc::new(session);
            let cfg = CfgSet::host(&session, &[]);
            let mut p = Program::new(&session);
            if lazy {
                p.preload(vec![crate::preload::PreCrate {
                    is_bin: false, harness: false,
                    name: "load_test".into(),
                    root: root.clone(),
                    edition: 2021,
                    cfg: cfg.clone(),
                    deps: Vec::new(),
                    
                    proc_macro: false,
                    image_deps: Vec::new(),
                    image_dep_names: Vec::new(),
                }]);
            }
            p.load_crate("load_test", &root, 2021, cfg, Vec::new()).unwrap();
            p.resolve_imports();
            assert!(p.errors.is_empty(), "{:?}", p.errors);
            p.body_memos.store(true, std::sync::atomic::Ordering::Relaxed);
            p
        };
        for prelude in [false, true] {
            let mut incremental = load(true);
            let mut full = load(true);
            let mut eager = load(false);
            let late = module(&incremental, "load_test::late");
            let misses = |scope, name| {
                let m = module(&incremental, scope);
                let mark = missing_mark();
                assert!(incremental.lookup_in_scope(m, incremental.syms.get(name).unwrap(), true).is_none());
                missing_since(mark)
            };
            assert!(misses("load_test::renamed", "Hit").is_empty());
            assert!(misses("load_test::renamed", "Alias").contains(&(late, String::new())));
            assert!(misses("load_test::pending_glob", "Thing").contains(&(late, "Thing".into())));
            let sees = |p: &Program| p.lookup_in_module(module(p, "load_test::sees"), p.syms.get("Shy").unwrap(), true, &mut Vec::new()).is_some();
            assert!(sees(&incremental) && !sees(&eager));
            // Restored collected images have waits/import indexes, but no derived
            // reverse graph. Exercise that one-time reconstruction as well.
            if prelude {
                incremental.load_graph = None;
            }
            // Model an anonymous lexical child without asking the body parser to
            // parse an unrelated function. Both resolvers see the same scope.
            for p in [&mut incremental, &mut full, &mut eager] {
                let parent = module(p, "load_test::consumer");
                let file = p.mods[parent as usize].file;
                let name = p.syms.intern("lexical");
                let def = p.add_def(Def {
                    kind: DefKind::Mod,
                    name,
                    parent: p.mods[parent as usize].def,
                    file,
                    item: ItemId(0),
                    sub: 0,
                    is_pub: false,
                    krate: 0,
                    scope: parent,
                });
                let m = p.new_module(def, None, Some(parent), 0, file);
                p.defs[def.0 as usize].sub = m;
                if prelude {
                    p.prelude_crate = Some(0);
                }
            }
            let mut names: Vec<String> = eager.syms.names().map(str::to_owned).collect();
            names.push("AbsentEverywhere".into());
            assert_eq!(incremental.skipped_files.len(), 4);
            for name in ["load_test::empty", "load_test::late", "load_test::other", "load_test::late::nested", "load_test::unrelated"] {
                assert_eq!(lookups(&incremental, &names), lookups(&full, &names));
                let isolated = module(&incremental, "load_test::isolated");
                let hit = incremental.syms.get("Hit").unwrap();
                let stable = incremental.scope_cache.get(&(isolated, hit, true)).unwrap();
                let m = module(&incremental, name);
                let (_, changed) = incremental.load_deferred_module_changes(m).unwrap();
                assert_eq!(changed, name != "load_test::empty");
                full_load(&mut full, module(&incremental, name));
                if !prelude {
                    assert_eq!(incremental.scope_cache.get(&(isolated, hit, true)), Some(stable));
                    assert!(incremental.trait_bind_cache.get(&isolated).is_some());
                    assert!(incremental.trait_scope.get(&isolated).is_some());
                }
                assert!(!incremental.scope_cache.contains(&(isolated, incremental.syms.get("AbsentEverywhere").unwrap(), true)));
                assert_eq!(incremental.deferred_waits, full.deferred_waits, "{name}: waits");
                assert_eq!(incremental.deferred_binds, full.deferred_binds, "{name}: bindings");
                assert_eq!(
                    incremental.imports.iter().map(|i| i.done).collect::<Vec<_>>(),
                    full.imports.iter().map(|i| i.done).collect::<Vec<_>>()
                );
                assert_eq!(lookups(&incremental, &names), lookups(&full, &names), "{name}");
            }
            assert_eq!(lookups(&incremental, &names), lookups(&eager, &names));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&RECORD_IMPORT_USES, std::sync::atomic::AtomicBool::new(false));
    reset(&RECORD_STRETCH, std::sync::atomic::AtomicU64::new(0));
    reset(&SHARED_STD, relax_session::sync::Mutex::new(None));
    reset(&SHARING, std::sync::atomic::AtomicBool::new(false));
    reset(&WORLD_WAITERS, std::sync::atomic::AtomicUsize::new(0));
    reset(&LOAD_STEPS, std::sync::atomic::AtomicU64::new(0));
    reset(&PARSE_AGAIN, std::sync::atomic::AtomicU64::new(0));
    reset(&STABLE_CLOSURE_NAME_FILE_MISSES, std::sync::atomic::AtomicU64::new(0));
    reset(&COLLECTING, std::sync::atomic::AtomicBool::new(false));
    reset(&COLLECT_MISSES, relax_session::sync::Mutex::new(Vec::new()));
}
