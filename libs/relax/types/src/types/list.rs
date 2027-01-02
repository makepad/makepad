//! Interned lists of ids (rustc_middle/src/ty/list.rs `List<T>`, GenericArgsRef): a type's
//! argument lists live once in the interner's list arena and a kind names one by a u32, so
//! a TyKind holds no heap pointer (it is Copy and maps from a collected image as is).
use super::*;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use super::index::Index;
use crate::CachePadded;

/// An interned list of `T` (u32-sized ids: TyId, DefId, or a trait object's (item, term,
/// bound regions) triples): the arena position of its first word and, below 7, its word count
/// (`Lists`). 0 is the empty list.
#[repr(transparent)]
pub struct List<T>(u32, std::marker::PhantomData<fn() -> T>);
pub type TyList = List<TyId>;

impl<T> List<T> {
    pub const EMPTY: Self = List(0, std::marker::PhantomData);
    /// Every empty list is EMPTY (interning returns it), so this needs no arena read.
    #[inline]
    pub fn is_empty(self) -> bool { self.0 == 0 }
    #[inline(always)]
    pub fn is_scratch(self) -> bool { super::scratch::is_scratch_raw(self.0) }
    pub(crate) fn from_raw(id: u32) -> Self { List(id, std::marker::PhantomData) }
    pub(crate) fn raw(self) -> u32 { self.0 }
}
impl<T> Clone for List<T> { #[inline] fn clone(&self) -> Self { *self } }
impl<T> Copy for List<T> {}
impl<T> PartialEq for List<T> { #[inline] fn eq(&self, o: &Self) -> bool { self.0 == o.0 } }
impl<T> Eq for List<T> {}
impl<T> Default for List<T> { fn default() -> Self { Self::EMPTY } }
impl<T> std::hash::Hash for List<T> { fn hash<H: std::hash::Hasher>(&self, h: &mut H) { self.0.hash(h) } }
impl<T> std::fmt::Debug for List<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "List({})", self.0) }
}

/// Element types a list holds: plain u32 words, `WORDS` per element.
/// SAFETY: implementors are exactly `WORDS` u32s (size, alignment, no padding, any value
/// this build wrote reads back as itself). Lists are deduplicated by their words alone, so an
/// element type whose first word is a tag keeps that tag's high nibble apart from every other
/// element type's (ShapeAbi 0x1, GenericArg 0x4, PackedBoundVar 0x5, PackedCanonicalVarKind 0x6,
/// PredefinedOpaque 0x7; ids are below 2^28).
pub unsafe trait ListElem: Copy + 'static {
    const WORDS: usize;
    #[inline(always)]
    fn is_scratch(self) -> bool { false }
    #[inline(always)]
    fn has_infer(self, _tys: &Types) -> bool { false }
}
unsafe impl ListElem for TyId {
    const WORDS: usize = 1;
    #[inline(always)]
    fn is_scratch(self) -> bool { super::scratch::is_scratch_raw(self.0) }
    #[inline(always)]
    fn has_infer(self, tys: &Types) -> bool {
        tys.fl(self) & TypeFlags::HAS_ANY_INFER.bits() != 0
    }
}
unsafe impl ListElem for DefId { const WORDS: usize = 1; }
unsafe impl ListElem for super::RegionId {
    const WORDS: usize = 1;
    #[inline(always)]
    fn has_infer(self, tys: &Types) -> bool { tys.is_re_var(self) }
}
unsafe impl ListElem for (DefId, TyId, u32) {
    const WORDS: usize = 3;
    #[inline(always)]
    fn is_scratch(self) -> bool { super::scratch::is_scratch_raw(self.1.0) }
    #[inline(always)]
    fn has_infer(self, tys: &Types) -> bool {
        tys.fl(self.1) & TypeFlags::HAS_ANY_INFER.bits() != 0
    }
}
const _: () = {
    assert!(std::mem::size_of::<TyId>() == 4 && std::mem::align_of::<TyId>() == 4);
    assert!(std::mem::size_of::<super::RegionId>() == 4 && std::mem::align_of::<super::RegionId>() == 4);
    assert!(std::mem::size_of::<DefId>() == 4 && std::mem::align_of::<DefId>() == 4);
    assert!(std::mem::size_of::<(DefId, TyId, u32)>() == 12 && std::mem::align_of::<(DefId, TyId, u32)>() == 4);
    assert!(std::mem::offset_of!((DefId, TyId, u32), 0) == 0);
    assert!(std::mem::offset_of!((DefId, TyId, u32), 1) == 4);
    assert!(std::mem::offset_of!((DefId, TyId, u32), 2) == 8);
};

/// Whether two lists hold the same words. Most hold one to three: a loop costs less than the
/// call a slice comparison makes.
#[inline]
pub(super) fn same_words(a: &[u32], b: &[u32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a == b)
}

/// Words per arena chunk; a list never crosses a chunk (chunks never move: `list` hands out
/// slices into them), so a list holds at most LIST_CHUNK - 1 words.
const LIST_CHUNK_BITS: u32 = 16;
pub(super) const LIST_CHUNK: usize = 1 << LIST_CHUNK_BITS;
/// 2^28 words at most (bit 31 is reserved for thread-local scratch lists).
const LIST_MAX_CHUNKS: usize = 1 << 12;
/// A list id's low bits: its word count, or LONG when a length word precedes the words.
const LEN_BITS: u32 = 3;
const LONG: u32 = (1 << LEN_BITS) - 1;

/// The list arena: each list is [words...], or [len, words...] from LONG words on, named by
/// `position of its first word << 3 | word count` (LONG: read the length word): most lists
/// hold one or two ids, so the count is in the id rather than in a word. Positions below
/// `mapped.len()` read from a collected image; later ones from chunks (zeroed, so skipped
/// words read 0). Lookups are lock-free (a list is complete before its slot publishes it).
pub(super) struct Lists {
    pub(super) mapped: &'static [u32],
    chunks: Box<[AtomicPtr<u32>]>,
    /// the next free position, on a line of its own: every list read reads the fields above
    end: CachePadded<AtomicU32>,
    /// the intern table: a slot is `hash << 32 | id`, so a probe reads a list's words only when
    /// the hash matches and a doubling reads no list at all. Its lock serialises position
    /// assignment and slot claims (slots are claimed in position order).
    index: Index<u64>,
}

// Raw chunk pointers are owned here; words are written once before publication.
unsafe impl Send for Lists {}
unsafe impl Sync for Lists {}

impl Drop for Lists {
    fn drop(&mut self) {
        for c in self.chunks.iter_mut() {
            let p = *c.get_mut();
            if !p.is_null() {
                unsafe { std::alloc::dealloc(p.cast(), Self::chunk_layout()) };
            }
        }
    }
}

impl Lists {
    /// `extra` lists' room in a restored image's delta index before they are interned (Index::reserve_delta).
    pub(super) fn reserve_delta(&self, extra: usize) {
        self.index.reserve_delta(extra);
    }

    /// Exact slot membership check safe under concurrent interning/table doubling in `self`:
    /// lock-free fast path, falling back to `self.index.lock()` on a miss in case a retired
    /// table's pages were discarded (`Index::find`).
    fn has_slot_exact(&self, h: u32, w: &[u32], id: u32) -> bool {
        if self.find(h, w) == Some(id) {
            return true;
        }
        let _g = self.index.lock();
        self.find(h, w) == Some(id)
    }

    /// True iff `self` (unused/private) is an exact word-for-word and slot-for-slot prefix of `live`.
    /// Safe to call while other threads concurrently intern into `live` (`front_read`).
    pub(super) fn is_prefix_of(&self, live: &Lists) -> bool {
        let (e0, e1) = (self.end(), live.end());
        if e0 > e1 {
            return false;
        }
        if !(0..e0).all(|p| self.word_at(p) == live.word_at(p)) {
            return false;
        }
        self.index.all_filled().all(|s| {
            let id = s as u32;
            let h = (s >> 32) as u32;
            let p = (id >> LEN_BITS) as usize;
            if id == 0 || p == 0 || p >= e0 {
                return false;
            }
            let n = match id & LONG {
                LONG => self.word_at(p - 1) as usize,
                n => n as usize,
            };
            if n == 0 || n > e0 - p {
                return false;
            }
            if p < self.mapped.len() && p + n > self.mapped.len() {
                return false;
            }
            live.has_slot_exact(h, self.words(id), id)
        })
    }

    /// Validate-before-mutate pass (called under exclusive/quiescent access on both `self` and `live`
    /// after `self.is_prefix_of(live)`): scans `live.index.all_filled()` (both `base` and `table`),
    /// verifies `live` holds no extra list slots below `e0` (exact bijection on `0..e0`), and returns
    /// the sorted post-`e0` slots to claim.
    pub(super) fn collect_top_up(&self, live: &Lists) -> Option<Vec<u64>> {
        let (e0, e1) = (self.end(), live.end());
        if e0 > e1 {
            return None;
        }
        let mut below = 0usize;
        let mut new = Vec::new();
        for s in live.index.all_filled() {
            let id = s as u32;
            let pos = (id >> LEN_BITS) as usize;
            let start = pos.checked_sub(usize::from((id & LONG) == LONG))?;
            if start < e0 {
                if pos >= e0 {
                    return None;
                }
                below += 1;
            } else {
                new.push(s);
            }
        }
        if below != self.index.count() {
            return None;
        }
        new.sort_unstable_by_key(|&s| (s as u32) >> LEN_BITS);
        Some(new)
    }

    /// Applies a validated `collect_top_up` slot list. Copies chunks via `copy_nonoverlapping`,
    /// allocating every live chunk in `e0..e1` (including all-zero chunks such as `[TyId(0)]`),
    /// and claims `new` in position order.
    pub(super) fn apply_top_up(&mut self, live: &Lists, new: Vec<u64>) {
        let (e0, e1) = (self.end(), live.end());
        debug_assert!(e0 <= e1);
        let mut p = e0;
        while p < e1 {
            let ci = p >> LIST_CHUNK_BITS;
            let chunk_end = ((ci + 1) << LIST_CHUNK_BITS).min(e1);
            if p < live.mapped.len() {
                let src_end = chunk_end.min(live.mapped.len());
                let dst = self.chunk(ci);
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        live.mapped.as_ptr().add(p),
                        dst.add(p & (LIST_CHUNK - 1)),
                        src_end - p,
                    );
                }
                p = src_end;
            } else {
                let src = live.chunks[ci].load(Ordering::Acquire);
                if !src.is_null() {
                    let dst = self.chunk(ci);
                    let off = p & (LIST_CHUNK - 1);
                    unsafe {
                        std::ptr::copy_nonoverlapping(src.add(off), dst.add(off), chunk_end - p);
                    }
                }
                p = chunk_end;
            }
        }
        // Guarantee every claimed post-mapped slot has an allocated chunk even if all words are 0.
        for &slot in &new {
            let pos = ((slot as u32) >> LEN_BITS) as usize;
            if pos >= self.mapped.len() {
                let _ = self.chunk(pos >> LIST_CHUNK_BITS);
            }
        }
        self.end.store(e1 as u32, Ordering::Release);
        let mut g = self.index.lock();
        for slot in new {
            let h = (slot >> 32) as u32;
            self.index.claim(&mut g, h, slot, || {
                self.index.table().filled().map(|s| ((s >> 32) as u32, s)).chain(std::iter::once((h, slot)))
            });
        }
    }

    pub(super) fn new() -> Self {
        Lists {
            mapped: &[],
            chunks: (0..LIST_MAX_CHUNKS).map(|_| AtomicPtr::new(std::ptr::null_mut())).collect(),
            // position 0 is never a list's (id 0 is the empty list)
            end: CachePadded::new(AtomicU32::new(1)),
            index: Index::new(),
        }
    }

    fn chunk_layout() -> std::alloc::Layout {
        std::alloc::Layout::array::<u32>(LIST_CHUNK).unwrap()
    }

    #[inline(always)]
    fn word(&self, p: usize) -> u32 {
        if p < self.mapped.len() {
            return unsafe { *self.mapped.get_unchecked(p) };
        }
        // Relaxed: whoever holds a list id got it after its words were published
        let c = unsafe { self.chunks.get_unchecked(p >> LIST_CHUNK_BITS) }.load(Ordering::Relaxed);
        unsafe { *c.add(p & (LIST_CHUNK - 1)) }
    }

    /// The words of list `id` (its elements).
    #[inline(always)]
    pub(super) fn words(&self, id: u32) -> &[u32] {
        if id == 0 {
            return &[];
        }
        let p = (id >> LEN_BITS) as usize;
        let n = match id & LONG {
            LONG => self.word(p - 1) as usize,
            n => n as usize,
        };
        if p < self.mapped.len() {
            return &self.mapped[p..p + n];
        }
        let c = unsafe { self.chunks.get_unchecked(p >> LIST_CHUNK_BITS) }.load(Ordering::Relaxed);
        unsafe { std::slice::from_raw_parts(c.add(p & (LIST_CHUNK - 1)), n) }
    }

    /// The elements of a region list.
    #[inline]
    pub(super) fn regions(&self, l: List<super::RegionId>) -> &[super::RegionId] {
        let w = self.words(l.raw());
        // SAFETY: as Types::list
        unsafe { std::slice::from_raw_parts(w.as_ptr() as *const super::RegionId, w.len()) }
    }

    /// Whether `id` names words inside the mapped prefix (a restored image's check).
    pub(super) fn mapped_holds(&self, id: u32) -> bool {
        let p = (id >> LEN_BITS) as usize;
        if id == 0 || p == 0 || p >= self.mapped.len() { return false; }
        let n = match id & LONG { LONG => self.mapped[p - 1] as usize, n => n as usize };
        n > 0 && n <= self.mapped.len() - p
    }

    /// The high half of the words' Fx hash as a slice (their count, then eight bytes at a time).
    #[inline]
    pub(super) fn hash_words(w: &[u32]) -> u32 {
        use std::hash::{Hash, Hasher};
        let mut hasher = crate::fxhash::FxHasher::default();
        let pair = |a: u32, b: u32| a.to_le() as u64 | (b.to_le() as u64) << 32;
        // most lists hold one to three words: the slice's own steps, without its loop
        match *w {
            [a] => { hasher.write_usize(1); hasher.write_u32(a.to_le()); }
            [a, b] => { hasher.write_usize(2); hasher.write_u64(pair(a, b)); }
            [a, b, c] => { hasher.write_usize(3); hasher.write_u64(pair(a, b)); hasher.write_u32(c.to_le()); }
            _ => w.hash(&mut hasher),
        }
        // the high half: the high bits of the multiplicative hash mix best
        (hasher.finish() >> 32) as u32
    }

    #[inline]
    pub(super) fn find(&self, h: u32, w: &[u32]) -> Option<u32> {
        let s = self.index.find(h, |s| (s >> 32) as u32 == h, |s| same_words(self.words(s as u32), w))?;
        Some(s as u32)
    }

    /// Interns `w` (a list's words): looked up without a lock; a new list takes the table's lock
    /// and is complete before its slot publishes it.
    pub(super) fn intern(&self, w: &[u32]) -> u32 {
        if w.is_empty() {
            return 0;
        }
        self.intern_hashed(Self::hash_words(w), w)
    }

    /// `intern` of words that are not empty, with their hash.
    fn intern_hashed(&self, h: u32, w: &[u32]) -> u32 {
        if let Some(id) = self.find(h, w) {
            return id;
        }
        let mut g = self.index.lock();
        if let Some(id) = self.find(h, w) {
            return id;
        }
        let long = w.len() >= LONG as usize;
        let head_words = long as usize;
        let need = w.len() + head_words;
        assert!(need <= LIST_CHUNK, "relax: interned list of {} words", w.len());
        let mut p = self.end.load(Ordering::Relaxed) as usize;
        if (p & (LIST_CHUNK - 1)) + need > LIST_CHUNK {
            p = (p | (LIST_CHUNK - 1)) + 1;
        }
        assert!(p >> LIST_CHUNK_BITS < LIST_MAX_CHUNKS, "relax: list arena full");
        let c = self.chunk(p >> LIST_CHUNK_BITS);
        let at = unsafe { c.add(p & (LIST_CHUNK - 1)) };
        unsafe {
            if long {
                at.write(w.len() as u32);
            }
            std::ptr::copy_nonoverlapping(w.as_ptr(), at.add(head_words), w.len());
        }
        self.end.store((p + need) as u32, Ordering::Release);
        let id = (((p + head_words) as u32) << LEN_BITS) | (w.len() as u32).min(LONG);
        debug_assert!(!super::scratch::is_scratch_raw(id));
        let slot = (h as u64) << 32 | id as u64;
        self.index.claim(&mut g, h, slot, || self.index.table().filled().map(|s| ((s >> 32) as u32, s)).chain(std::iter::once((h, slot))));
        id
    }

    /// Chunk `ci`, allocated (zeroed) by the first list that needs it (the table's lock is held,
    /// or the interner is not shared yet).
    fn chunk(&self, ci: usize) -> *mut u32 {
        let c = self.chunks[ci].load(Ordering::Acquire);
        if !c.is_null() {
            return c;
        }
        let new = unsafe { std::alloc::alloc_zeroed(Self::chunk_layout()) as *mut u32 };
        if new.is_null() {
            std::alloc::handle_alloc_error(Self::chunk_layout());
        }
        self.chunks[ci].store(new, Ordering::Release);
        new
    }

    /// Positions in use (the image's word count).
    pub(super) fn end(&self) -> usize {
        self.end.load(Ordering::Acquire) as usize
    }

    /// Frees the intern tables replaced by growth (`self` is not shared).
    pub(super) fn free_retired(&mut self) {
        self.index.free_retired();
    }

    /// Lists interned (memory report).
    pub(super) fn count(&self) -> usize {
        self.index.count()
    }

    /// Bytes held: allocated chunks and the intern table.
    pub(super) fn heap_bytes(&self) -> (usize, usize) {
        let chunks = self.chunks.iter().filter(|c| !c.load(Ordering::Relaxed).is_null()).count();
        (chunks * LIST_CHUNK * 4, self.index.bytes())
    }

    /// The word at position `p`; a skipped one as 0 (its chunk may never have been allocated).
    fn word_at(&self, p: usize) -> u32 {
        if p < self.mapped.len() { return self.mapped[p]; }
        let c = self.chunks[p >> LIST_CHUNK_BITS].load(Ordering::Acquire);
        if c.is_null() { 0 } else { unsafe { *c.add(p & (LIST_CHUNK - 1)) } }
    }

    /// The words from `from` to `end` as bytes (an image section's tail, taken once), asking
    /// `stop` every 64Ki words (None: it said yes)
    pub(super) fn tail_word_bytes(&self, from: usize, end: usize, stop: &dyn Fn() -> bool) -> Option<Vec<u8>> {
        let mut b = Vec::with_capacity(end.saturating_sub(from) * 4);
        for p in from..end {
            if (p - from) % (1 << 16) == (1 << 16) - 1 && stop() { return None; }
            b.extend_from_slice(&self.word_at(p).to_ne_bytes());
        }
        Some(b)
    }

    /// The image's view of the table: the end position and the slots of the lists below it.
    /// Read under the lock, so every list below the end is in the table read; a list claimed
    /// since lies past the end and reads as empty, which cuts no other list's probe run (slots
    /// are claimed in position order). A table replaced meanwhile is held as it was (pinned).
    /// `stop`: as Table::snapshot.
    pub(super) fn image_slots(&self, stop: &dyn Fn() -> bool) -> Option<(usize, Vec<u64>)> {
        let (end, t) = self.index.pin(|| self.end());
        // (a slot is `hash << 32 | id`: a merge with a mapped base puts each at its hash's home)
        Some((end, self.index.snapshot(&t, |s| ((s as u32) >> LEN_BITS) as usize >= 1 && (((s as u32) >> LEN_BITS) as usize) < end, |s| (s >> 32) as u32, stop)?))
    }

    /// A collected image's words and intern table of `count` lists (its slots probed where they
    /// are mapped: Index::restored_mapped); new lists follow the mapped words.
    pub(super) fn restored(mapped: &'static [u32], slots: &'static [u64], count: usize) -> Option<Self> {
        if mapped.first() != Some(&0) || mapped.len() >= LIST_MAX_CHUNKS * LIST_CHUNK {
            return None;
        }
        let index = Index::restored_mapped(slots, count)?;
        let mut l = Lists::new();
        l.index = index;
        l.mapped = mapped;
        *l.end.get_mut() = mapped.len() as u32;
        Some(l)
    }
}

impl Types {
    /// The elements of an interned list.
    #[inline(always)]
    pub fn list<T: ListElem>(&self, l: List<T>) -> &[T] {
        if l.is_scratch() {
            let (ptr, len) = super::scratch::list_words(self.instance_id, l.0);
            // SAFETY: scratch lists of T were interned from &[T] and chunks never move while live.
            return unsafe { std::slice::from_raw_parts(ptr as *const T, len / T::WORDS) };
        }
        let w = self.lists.words(l.0);
        // SAFETY: lists of T were interned from &[T] (ListElem: T is WORDS plain u32s)
        unsafe { std::slice::from_raw_parts(w.as_ptr() as *const T, w.len() / T::WORDS) }
    }

    /// Interns a list (`List::EMPTY` for an empty one).
    pub fn mk_list<T: ListElem>(&self, v: &[T]) -> List<T> {
        if v.is_empty() {
            return List::EMPTY;
        }
        // SAFETY: as `list`
        let w = unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u32, v.len() * T::WORDS) };
        if v.iter().any(|e| e.is_scratch()) {
            return List(super::scratch::intern_list(self.instance_id, w), std::marker::PhantomData);
        }
        if self.scratch_active() && v.iter().any(|e| e.has_infer(self)) {
            let h = Lists::hash_words(w);
            // The frame first: a list already interned there keeps its id even if another thread
            // has interned the same words globally since.
            if let Some(id) = super::scratch::find_list(self.instance_id, h, w) {
                return List(id, std::marker::PhantomData);
            }
            if let Some(id) = self.lists.find(h, w) {
                return List(id, std::marker::PhantomData);
            }
            return List(super::scratch::intern_list_hashed(self.instance_id, h, w), std::marker::PhantomData);
        }
        List(self.intern_permanent_words(w), std::marker::PhantomData)
    }

    /// `Lists::intern` of words that name no scratch id, one or two of them asked in the
    /// thread's `INTERNED` first.
    #[inline]
    fn intern_permanent_words(&self, w: &[u32]) -> u32 {
        let words = match *w {
            [a] => [a, 0],
            [a, b] => [a, b],
            _ => return self.lists.intern(w),
        };
        let (h, len) = (Lists::hash_words(w), w.len() as u32);
        INTERNED.with(|c| {
            let slot = &c.lists[(h >> (32 - INTERNED_BITS)) as usize];
            let hit = slot.get();
            if hit.types == self.instance_id && hit.words == words && hit.len == len {
                return hit.id;
            }
            let id = self.lists.intern_hashed(h, w);
            slot.set(InternedList { types: self.instance_id, words, len, id });
            id
        })
    }
}
