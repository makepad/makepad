#![forbid(unsafe_code)]
//! A slot arena in 4,096-slot pages (DOD-10B).
//!
//! A contiguous `Vec<Option<T>>` arena keeps its whole length while one
//! high-index slot lives, and growing it copies everything into an
//! allocation twice the size. Here each page is its own heap allocation:
//! growth allocates one page, and a page whose last slot dies is freed at
//! the end of the next sweep even when higher pages still hold survivors.
//!
//! Slot `i` lives on page `i >> PAGE_SHIFT` at `i & PAGE_MASK`; a page
//! covers exactly `PAGE_WORDS` words of the heap's allocation and mark bit
//! sets. Allocation fills the lowest resident page with room first and
//! makes a new page (in the lowest hole, else at the end) only when every
//! resident page is full, so live slots pack towards low pages.
//!
//! Two page bit sets keep those choices cheap: `open_bits` marks the
//! resident pages with room and `hole_bits` the pages not resident, so the
//! next candidate is a `trailing_zeros` scan over one word per 64 pages,
//! never a walk over the page table. No bit is set at or past `pages.len()`.
//!
//! The generational collector wraps mutable object and side arenas in
//! `RememberedArena` (`gc_gen.rs`). Other arenas need no write barrier.

pub(crate) const PAGE_SHIFT: u32 = 12;
pub(crate) const PAGE_SIZE: usize = 1 << PAGE_SHIFT;
pub(crate) const PAGE_MASK: usize = PAGE_SIZE - 1;
/// `u64` words of a slot bit set per page.
pub(crate) const PAGE_WORDS: usize = PAGE_SIZE / 64;

type Page<T> = Box<[Option<T>; PAGE_SIZE]>;

/// Slots below `bump` are live or in the free bitmap. Its summary has
/// one bit per nonempty word, so removing or finding a run of free slots
/// never walks the page. A fresh page needs only the bump pointer.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
struct PageMeta {
    live: u16,
    bump: u16,
    free_words: u64,
    free: Option<Box<[u64; PAGE_WORDS]>>,
}

impl PageMeta {
    /// Take up to `limit` consecutive slots, starting at the lowest free
    /// slot. A bitmap run stays in one word.
    #[inline(always)]
    fn alloc(&mut self, limit: usize) -> (usize, usize) {
        if self.free_words == 0 {
            let slot = self.bump as usize;
            let count = if limit == 1 { 1 } else { limit.min(PAGE_SIZE - slot) };
            self.live += count as u16;
            self.bump += count as u16;
            return (slot, count);
        }
        let w = self.free_words.trailing_zeros() as usize;
        let bits = &mut self.free.as_mut().expect("free word")[w];
        let start = bits.trailing_zeros() as usize;
        let count = if limit == 1 {
            *bits &= *bits - 1;
            1
        } else {
            let count = limit.min((*bits >> start).trailing_ones() as usize);
            *bits &= !((u64::MAX >> (64 - count)) << start);
            count
        };
        self.live += count as u16;
        if *bits == 0 {
            self.free_words &= self.free_words - 1;
        }
        (w * 64 + start, count)
    }

    /// Live slots in a side arena, which has no allocation bit set.
    #[inline]
    fn occupied(&self, w: usize) -> u64 {
        let count = (self.bump as usize - w * 64).min(64);
        let free = self.free.as_ref().map_or(0, |words| words[w]);
        (u64::MAX >> (64 - count)) & !free
    }

    #[inline]
    fn release(&mut self, w: usize, bits: u64) {
        self.live -= bits.count_ones() as u16;
        if self.live == 0 {
            *self = Self::default();
        } else {
            self.free_words |= 1u64 << w;
            self.free.get_or_insert_with(|| Box::new([0; PAGE_WORDS]))[w] |= bits;
        }
    }
}

pub(crate) struct PagedArena<T> {
    pages: Vec<Option<Page<T>>>,
    meta: Vec<PageMeta>,
    /// Bit `p`: page `p` is resident and has an empty slot.
    open_bits: Vec<u64>,
    /// Bit `p`: page `p` is a hole (not resident), below `pages.len()`.
    hole_bits: Vec<u64>,
    /// Lowest resident page with an empty slot, or `pages.len()`.
    alloc_hint: usize,
    /// Lowest non-resident page (a hole), or `pages.len()`.
    hole_hint: usize,
    live_total: usize,
    resident: usize,
}

impl<T> Default for PagedArena<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// A page of empty slots, built in place on the heap: never a
/// `[None; PAGE_SIZE]` temporary on the stack.
fn alloc_page<T>() -> Page<T> {
    let mut v = Vec::with_capacity(PAGE_SIZE);
    v.resize_with(PAGE_SIZE, || None);
    v.into_boxed_slice().try_into().ok().expect("exact PAGE_SIZE")
}

#[inline(always)]
fn set_bit(bits: &mut [u64], p: usize, on: bool) {
    let (w, m) = (p >> 6, 1u64 << (p & 63));
    if on { bits[w] |= m } else { bits[w] &= !m }
}

/// The lowest set bit at or after `from`, or `none`. O(words scanned).
#[inline]
fn next_set(bits: &[u64], from: usize, none: usize) -> usize {
    let mut w = from >> 6;
    let Some(&first) = bits.get(w) else { return none };
    let mut word = first & (!0u64 << (from & 63));
    loop {
        if word != 0 {
            return (w << 6) + word.trailing_zeros() as usize;
        }
        w += 1;
        match bits.get(w) {
            Some(&next) => word = next,
            None => return none,
        }
    }
}

impl<T> PagedArena<T> {
    pub(crate) const fn new() -> Self {
        Self {
            pages: Vec::new(),
            meta: Vec::new(),
            open_bits: Vec::new(),
            hole_bits: Vec::new(),
            alloc_hint: 0,
            hole_hint: 0,
            live_total: 0,
            resident: 0,
        }
    }

    /// Opaque allocation identity only. No page or slot is read through it.
    #[inline]
    pub(crate) fn table_identity(&self) -> *const () {
        self.pages.as_ptr().cast()
    }

    /// Directory of nullable, thin Box pointers. Only an allocated slot
    /// can be read, and insertion or reclamation can move the directory.
    #[inline]
    pub(crate) fn page_table(&self) -> *const *const Option<T> {
        self.pages.as_ptr().cast()
    }

    /// Stores `item` in the lowest resident page with room. O(1), plus a
    /// scan of one bit-set word per 64 pages when this fills the page.
    #[inline(always)]
    pub(crate) fn insert(&mut self, item: T) -> u32 {
        let p = self.alloc_hint;
        if p >= self.pages.len() {
            return self.insert_new_page(item);
        }
        let m = &mut self.meta[p];
        let (slot, _) = m.alloc(1);
        let full = m.live as usize == PAGE_SIZE;
        self.live_total += 1;
        let page = self.pages[p].as_deref_mut().expect("alloc_hint names a resident page");
        // Prove the slot is vacant before overwriting it, so the fast path
        // never needs drop glue for the previous value.
        assert!(page[slot].is_none(), "arena handed out a live slot");
        page[slot] = Some(item);
        if full {
            self.close_page(p);
        }
        let idx = ((p << PAGE_SHIFT) | slot) as u32;
        assert!(idx < u32::MAX, "arena exhausted the 32-bit slot space");
        idx
    }

    /// As repeated insertions, but the caller has checked that resident
    /// pages can hold the whole batch. No page table growth is possible.
    pub(crate) fn insert_resident(&mut self, mut ids: &mut [u32], make: impl Fn() -> T) {
        while !ids.is_empty() {
            let p = self.alloc_hint;
            let m = &mut self.meta[p];
            let (start, count) = m.alloc(ids.len());
            let page = self.pages[p].as_deref_mut().expect("resident page");
            let first = ((p << PAGE_SHIFT) | start) as u32;
            assert!(first <= u32::MAX - count as u32, "arena exhausted the 32-bit slot space");
            let (batch, tail) = ids.split_at_mut(count);
            for (i, (id, slot)) in batch.iter_mut().zip(&mut page[start..start + count]).enumerate() {
                assert!(slot.is_none(), "arena handed out a live slot");
                *slot = Some(make());
                *id = first + i as u32;
            }
            ids = tail;
            self.live_total += count;
            if m.live as usize == PAGE_SIZE {
                self.close_page(p);
            }
        }
    }

    fn close_page(&mut self, p: usize) {
        set_bit(&mut self.open_bits, p, false);
        self.alloc_hint = self.next_open_page(p + 1);
    }

    /// Every resident page is full: make one in the lowest hole, else at the end.
    #[cold]
    #[inline(never)]
    fn insert_new_page(&mut self, item: T) -> u32 {
        let h = self.hole_hint;
        assert!(h < 1 << (32 - PAGE_SHIFT), "arena exhausted the 32-bit slot space");
        let mut page = alloc_page::<T>();
        page[0] = Some(item);
        let meta = PageMeta { live: 1, bump: 1, ..PageMeta::default() };
        if h < self.pages.len() {
            self.pages[h] = Some(page);
            self.meta[h] = meta;
            set_bit(&mut self.hole_bits, h, false);
            self.hole_hint = self.next_hole(h + 1);
        } else {
            self.pages.push(Some(page));
            self.meta.push(meta);
            let words = self.pages.len().div_ceil(64);
            self.open_bits.resize(words, 0);
            self.hole_bits.resize(words, 0);
            self.hole_hint = self.pages.len();
        }
        set_bit(&mut self.open_bits, h, true);
        self.alloc_hint = h;
        self.live_total += 1;
        self.resident += 1;
        (h << PAGE_SHIFT) as u32
    }

    #[inline]
    fn next_open_page(&self, from: usize) -> usize {
        next_set(&self.open_bits, from, self.pages.len())
    }

    #[inline]
    fn next_hole(&self, from: usize) -> usize {
        next_set(&self.hole_bits, from, self.pages.len())
    }

    #[inline(always)]
    pub(crate) fn get(&self, idx: u32) -> Option<&T> {
        self.pages.get((idx >> PAGE_SHIFT) as usize)?.as_deref()?[idx as usize & PAGE_MASK].as_ref()
    }

    /// Reuse a borrowed page while tracing nearby IDs in discovery order.
    pub(crate) fn page_lookup<'a>(&'a self) -> impl FnMut(u32) -> Option<&'a T> {
        let mut base = 0u32;
        let mut page: &'a [Option<T>] = &[];
        move |id| {
            if let Some(slot) = page.get(id.wrapping_sub(base) as usize) {
                return slot.as_ref();
            }
            let next = self.pages.get((id >> PAGE_SHIFT) as usize)?.as_deref()?;
            base = id & !(PAGE_MASK as u32);
            page = next;
            next[id as usize & PAGE_MASK].as_ref()
        }
    }

    /// The live slot `idx` to change, if present.
    #[inline(always)]
    pub(crate) fn get_mut(&mut self, idx: u32) -> Option<&mut T> {
        self.pages.get_mut((idx >> PAGE_SHIFT) as usize)?.as_deref_mut()?[idx as usize & PAGE_MASK].as_mut()
    }

    /// Borrow distinct occupied slots, also when they share one page.
    #[inline]
    pub(crate) fn get_mut_and_ref(&mut self, write: u32, read: u32) -> Option<(&mut T, &T)> {
        let wp = (write >> PAGE_SHIFT) as usize;
        let rp = (read >> PAGE_SHIFT) as usize;
        let w = write as usize & PAGE_MASK;
        let r = read as usize & PAGE_MASK;
        let (dst, src) = if wp == rp {
            let page = self.pages.get_mut(wp)?.as_deref_mut()?;
            let [dst, src] = page.get_disjoint_mut([w, r]).ok()?;
            (dst, &*src)
        } else {
            let [dst, src] = self.pages.get_disjoint_mut([wp, rp]).ok()?;
            (&mut dst.as_deref_mut()?[w], &src.as_deref()?[r])
        };
        Some((dst.as_mut()?, src.as_ref()?))
    }

    #[inline(always)]
    pub(crate) fn get_live(&self, idx: u32) -> &T {
        self.pages[(idx >> PAGE_SHIFT) as usize].as_deref().expect("live page")[idx as usize & PAGE_MASK]
            .as_ref()
            .expect("live slot")
    }

    /// As `get_mut` for a slot known to be live.
    #[inline(always)]
    pub(crate) fn get_live_mut(&mut self, idx: u32) -> &mut T {
        self.pages[(idx >> PAGE_SHIFT) as usize].as_deref_mut().expect("live page")[idx as usize & PAGE_MASK]
            .as_mut()
            .expect("live slot")
    }

    #[inline(always)]
    pub(crate) fn is_live(&self, idx: u32) -> bool {
        self.get(idx).is_some()
    }

    /// Empties slot `idx`; the slot goes back to its page.
    pub(crate) fn remove(&mut self, idx: u32) -> Option<T> {
        let p = (idx >> PAGE_SHIFT) as usize;
        let slot = idx as usize & PAGE_MASK;
        let item = self.pages.get_mut(p)?.as_deref_mut()?.get_mut(slot)?.take()?;
        self.meta[p].release(slot / 64, 1u64 << (slot % 64));
        self.live_total -= 1;
        set_bit(&mut self.open_bits, p, true);
        self.alloc_hint = self.alloc_hint.min(p);
        Some(item)
    }

    #[inline]
    fn clear_word(page: &mut [Option<T>; PAGE_SIZE], word: usize, mut dead: u64, visit: &mut impl FnMut(u32, &T)) {
        let start = (word % PAGE_WORDS) * 64;
        let slots = &mut page[start..start + 64];
        let base = (word * 64) as u32;
        if dead == u64::MAX {
            for (i, slot) in slots.iter_mut().enumerate() {
                visit(base + i as u32, slot.as_ref().expect("allocated slot"));
                *slot = None;
            }
        } else {
            while dead != 0 {
                let i = dead.trailing_zeros();
                dead &= dead - 1;
                let slot = &mut slots[i as usize];
                visit(base + i, slot.as_ref().expect("allocated slot"));
                *slot = None;
            }
        }
    }

    /// The allocation bitmap identified these dead slots. Keep empty pages
    /// resident for the next nursery, updating the free list once per word.
    pub(crate) fn remove_word(&mut self, word: usize, dead: u64, visit: &mut impl FnMut(u32, &T)) {
        let p = word / PAGE_WORDS;
        let page = self.pages[p].as_deref_mut().expect("allocated page");
        Self::clear_word(page, word, dead, visit);
        self.meta[p].release(word % PAGE_WORDS, dead);
        self.live_total -= dead.count_ones() as usize;
        set_bit(&mut self.open_bits, p, true);
        self.alloc_hint = self.alloc_hint.min(p);
    }

    /// Reclaims unmarked slots, visiting each dead value for side data
    /// before Rust drops it. The GC runs host finalizers only after this
    /// pass. Empty pages need no free bitmap or per-slot stores.
    pub(crate) fn sweep(&mut self, alloc: &mut [u64], marks: &[u64], dead: impl FnMut(&T)) {
        self.sweep_pages(Some(alloc), marks, dead);
    }

    pub(crate) fn sweep_side(&mut self, marks: &[u64]) {
        self.sweep_pages(None, marks, |_| {});
    }

    fn sweep_pages(&mut self, mut alloc: Option<&mut [u64]>, marks: &[u64], mut on_dead: impl FnMut(&T)) {
        for p in 0..self.pages.len() {
            let Some(page) = self.pages[p].as_deref_mut() else { continue };
            let first = p * PAGE_WORDS;
            let meta = &mut self.meta[p];
            if meta.live == 0 { continue; }
            let end = first + (meta.bump as usize).div_ceil(64);
            let marked = &marks[first..end];
            let mut words = alloc.as_deref_mut().map(|bits| &mut bits[first..end]);
            if marked.iter().all(|&m| m == 0) {
                for item in page[..meta.bump as usize].iter().flatten() {
                    on_dead(item);
                }
                self.live_total -= meta.live as usize;
                *meta = PageMeta::default();
                self.pages[p] = None;
                self.resident -= 1;
                if let Some(bits) = words { bits.fill(0); }
                set_bit(&mut self.open_bits, p, false);
                set_bit(&mut self.hole_bits, p, true);
                self.hole_hint = self.hole_hint.min(p);
                continue;
            }
            for (w, &marked) in marked.iter().enumerate() {
                let allocated = match &words {
                    Some(bits) => bits[w],
                    None => meta.occupied(w),
                };
                let dead = allocated & !marked;
                if dead == 0 {
                    continue;
                }
                Self::clear_word(page, first + w, dead, &mut |_, item| on_dead(item));
                if let Some(bits) = &mut words { bits[w] &= marked; }
                meta.release(w, dead);
                self.live_total -= dead.count_ones() as usize;
                set_bit(&mut self.open_bits, p, true);
                if meta.live == 0 { break; }
            }
        }
        self.alloc_hint = self.next_open_page(0);
    }

    /// Frees every resident page with no live slot, drops trailing holes,
    /// and gives back spare capacity of the page table.
    /// Returns how many pages it freed. O(pages).
    pub(crate) fn reclaim_empty_pages(&mut self) -> usize {
        let mut freed = 0;
        for (p, (page, m)) in self.pages.iter_mut().zip(self.meta.iter_mut()).enumerate() {
            if page.is_none() {
                continue;
            }
            if m.live == 0 {
                *page = None;
                *m = PageMeta::default();
                set_bit(&mut self.open_bits, p, false);
                set_bit(&mut self.hole_bits, p, true);
                freed += 1;
            }
        }
        self.resident -= freed;
        while self.pages.last().is_some_and(Option::is_none) {
            self.pages.pop();
            self.meta.pop();
            set_bit(&mut self.hole_bits, self.pages.len(), false);
        }
        let words = self.pages.len().div_ceil(64);
        self.open_bits.truncate(words);
        self.hole_bits.truncate(words);
        if self.pages.capacity() >= 64 && self.pages.capacity() > self.pages.len() * 4 {
            self.pages.shrink_to_fit();
            self.meta.shrink_to_fit();
            self.open_bits.shrink_to_fit();
            self.hole_bits.shrink_to_fit();
        }
        self.alloc_hint = self.next_open_page(0);
        self.hole_hint = self.next_hole(0);
        freed
    }

    #[inline]
    pub(crate) fn live_count(&self) -> usize {
        self.live_total
    }

    /// One past the highest slot index any page covers.
    #[inline]
    pub(crate) fn slot_bound(&self) -> usize {
        self.pages.len() * PAGE_SIZE
    }

    #[cfg(test)]
    pub(crate) fn page_count(&self) -> usize {
        self.pages.len()
    }

    #[cfg(test)]
    pub(crate) fn has_page(&self, p: usize) -> bool {
        self.pages.get(p).is_some_and(Option::is_some)
    }

    /// Pages holding memory, live slots or not. O(1).
    #[inline]
    pub(crate) fn resident_pages(&self) -> usize {
        self.resident
    }

    /// Slots of the resident pages. O(1).
    #[inline]
    pub(crate) fn resident_slots(&self) -> usize {
        self.resident_pages() * PAGE_SIZE
    }

    /// Live slots in index order. O(resident slots).
    pub(crate) fn iter(&self) -> impl Iterator<Item = (u32, &T)> {
        self.pages.iter().enumerate().filter_map(|(p, page)| Some((p, page.as_deref()?))).flat_map(|(p, page)| {
            page.iter().enumerate().filter_map(move |(s, slot)| Some((((p << PAGE_SHIFT) | s) as u32, slot.as_ref()?)))
        })
    }

    /// A copy with every live slot at the same index, mapped by `f`; `None`
    /// when `f` refuses a slot. Pages, holes, free bitmaps and hints match.
    pub(crate) fn try_clone_with(&self, mut f: impl FnMut(&T) -> Option<T>) -> Option<Self> {
        let mut pages = Vec::with_capacity(self.pages.len());
        for (page, m) in self.pages.iter().zip(&self.meta) {
            pages.push(match page {
                None => None,
                Some(src) => {
                    let mut dst = alloc_page::<T>();
                    let used = m.bump as usize;
                    for (d, s) in dst[..used].iter_mut().zip(&src[..used]) {
                        if let Some(s) = s {
                            *d = Some(f(s)?);
                        }
                    }
                    Some(dst)
                }
            });
        }
        Some(Self {
            pages,
            meta: self.meta.clone(),
            open_bits: self.open_bits.clone(),
            hole_bits: self.hole_bits.clone(),
            alloc_hint: self.alloc_hint,
            hole_hint: self.hole_hint,
            live_total: self.live_total,
            resident: self.resident,
        })
    }

    pub(crate) fn clone_with(&self, mut f: impl FnMut(&T) -> T) -> Self {
        self.try_clone_with(|t| Some(f(t))).expect("infallible clone")
    }

    /// Asserts every invariant of the arena: occupancy and free bitmaps per
    /// page, the page bit sets and hints, the live and resident totals, and
    /// `is_alloc(i) == slot i is live`. `reclaimed`: right after
    /// `reclaim_empty_pages` (no empty resident page, no trailing hole).
    #[cfg(test)]
    pub(crate) fn check(&self, name: &str, reclaimed: bool, is_alloc: impl Fn(usize) -> bool) {
        assert_eq!(self.pages.len(), self.meta.len(), "{name}: one meta per page");
        let words = self.pages.len().div_ceil(64);
        assert_eq!((self.open_bits.len(), self.hole_bits.len()), (words, words), "{name}: page bit sets cover the pages");
        let bit = |bits: &[u64], p: usize| bits[p >> 6] >> (p & 63) & 1 == 1;
        for p in self.pages.len()..words * 64 {
            assert!(!bit(&self.open_bits, p) && !bit(&self.hole_bits, p), "{name}: no page bit past the pages ({p})");
        }
        let mut live_total = 0;
        for (p, (page, m)) in self.pages.iter().zip(&self.meta).enumerate() {
            let open = page.is_some() && (m.live as usize) < PAGE_SIZE;
            assert_eq!((bit(&self.open_bits, p), bit(&self.hole_bits, p)), (open, page.is_none()), "{name}: page bits of {p}");
            let Some(page) = page else {
                assert_eq!(*m, PageMeta::default(), "{name}: hole {p} has no occupancy");
                assert!((0..PAGE_SIZE).all(|s| !is_alloc((p << PAGE_SHIFT) | s)), "{name}: hole {p} has no alloc bits");
                continue;
            };
            let live = page.iter().filter(|s| s.is_some()).count();
            assert_eq!(live, m.live as usize, "{name}: page {p} live count");
            assert!(!reclaimed || live > 0, "{name}: empty page {p} survived reclaim");
            let mut free = 0;
            for w in 0..PAGE_WORDS {
                let bits = m.free.as_ref().map_or(0, |f| f[w]);
                assert_eq!(m.free_words >> w & 1 != 0, bits != 0, "{name}: page {p} free word {w}");
                free += bits.count_ones() as usize;
                for i in 0..64 {
                    let s = w * 64 + i;
                    let vacant = bits >> i & 1 != 0;
                    assert_eq!(vacant, page[s].is_none() && s < m.bump as usize, "{name}: page {p} free slot {s}");
                    assert_eq!(page[s].is_some(), is_alloc((p << PAGE_SHIFT) | s), "{name}: alloc bit of {p}:{s}");
                }
            }
            assert_eq!(m.bump as usize, live + free, "{name}: page {p} bump = live + free");
            live_total += live;
        }
        assert_eq!(live_total, self.live_total, "{name}: live total");
        assert_eq!(self.resident, self.pages.iter().filter(|p| p.is_some()).count(), "{name}: resident pages");
        assert!(!reclaimed || self.pages.last().is_none_or(Option::is_some), "{name}: no trailing hole");
        assert_eq!(self.alloc_hint, self.next_open_page(0), "{name}: alloc_hint is the lowest open page");
        assert_eq!(self.hole_hint, self.next_hole(0), "{name}: hole_hint is the lowest hole");
    }
}
