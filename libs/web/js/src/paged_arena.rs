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

pub(crate) const PAGE_SHIFT: u32 = 12;
pub(crate) const PAGE_SIZE: usize = 1 << PAGE_SHIFT;
pub(crate) const PAGE_MASK: usize = PAGE_SIZE - 1;
/// `u64` words of a slot bit set per page.
pub(crate) const PAGE_WORDS: usize = PAGE_SIZE / 64;

type Page<T> = Box<[Option<T>; PAGE_SIZE]>;

/// One page's occupancy. On a resident page `bump == live + free.len()`:
/// slots `bump..` were never handed out since the page was (re)made, and
/// `free` lists the empty slots below `bump`. A page whose `live` falls to
/// zero restarts at `bump = 0` with no free list; a hole has the default.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(crate) struct PageMeta {
    pub(crate) live: u16,
    pub(crate) bump: u16,
    pub(crate) free: Vec<u16>,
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

    /// Each element is a nullable, thin Box pointer to a fixed-size slot array.
    /// The caller refreshes this view after every borrow of the arena.
    pub(crate) fn page_table(&mut self) -> (*mut *mut Option<T>, usize) {
        (self.pages.as_mut_ptr().cast(), self.pages.len())
    }

    /// Stores `item` in the lowest resident page with room. O(1), plus a
    /// scan of one bit-set word per 64 pages when this fills the page.
    #[inline]
    pub(crate) fn insert(&mut self, item: T) -> u32 {
        let p = self.alloc_hint;
        if p >= self.pages.len() {
            return self.insert_new_page(item);
        }
        let m = &mut self.meta[p];
        let slot = match m.free.pop() {
            Some(s) => s as usize,
            None => {
                m.bump += 1;
                m.bump as usize - 1
            }
        };
        m.live += 1;
        let full = m.live as usize == PAGE_SIZE;
        self.live_total += 1;
        let page = self.pages[p].as_deref_mut().expect("alloc_hint names a resident page");
        debug_assert!(page[slot].is_none(), "slot {slot} of page {p} handed out twice");
        page[slot] = Some(item);
        if full {
            set_bit(&mut self.open_bits, p, false);
            self.alloc_hint = self.next_open_page(p + 1);
        }
        let idx = ((p << PAGE_SHIFT) | slot) as u32;
        assert!(idx < u32::MAX, "arena exhausted the 32-bit slot space");
        idx
    }

    /// Every resident page is full: make one in the lowest hole, else at the end.
    #[cold]
    #[inline(never)]
    fn insert_new_page(&mut self, item: T) -> u32 {
        let h = self.hole_hint;
        assert!(h < 1 << (32 - PAGE_SHIFT), "arena exhausted the 32-bit slot space");
        let mut page = alloc_page::<T>();
        page[0] = Some(item);
        let meta = PageMeta { live: 1, bump: 1, free: Vec::new() };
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

    #[inline(always)]
    pub(crate) fn get_mut(&mut self, idx: u32) -> Option<&mut T> {
        self.pages.get_mut((idx >> PAGE_SHIFT) as usize)?.as_deref_mut()?[idx as usize & PAGE_MASK].as_mut()
    }

    #[inline(always)]
    pub(crate) fn get_live(&self, idx: u32) -> &T {
        self.pages[(idx >> PAGE_SHIFT) as usize].as_deref().expect("live page")[idx as usize & PAGE_MASK]
            .as_ref()
            .expect("live slot")
    }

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
        self.remove_in_page((idx >> PAGE_SHIFT) as usize, idx as usize & PAGE_MASK)
    }

    /// Empties `slot` of page `p`. A page left with no live slot keeps its
    /// memory until `reclaim_empty_pages`, and starts over at slot 0 if
    /// allocation reaches it first.
    #[inline]
    pub(crate) fn remove_in_page(&mut self, p: usize, slot: usize) -> Option<T> {
        let item = self.pages.get_mut(p)?.as_deref_mut()?.get_mut(slot)?.take()?;
        let m = &mut self.meta[p];
        m.live -= 1;
        if m.live > 0 {
            m.free.push(slot as u16);
        } else {
            m.bump = 0;
            m.free = Vec::new();
        }
        self.live_total -= 1;
        set_bit(&mut self.open_bits, p, true);
        self.alloc_hint = self.alloc_hint.min(p);
        Some(item)
    }

    /// Frees every resident page with no live slot, drops trailing holes,
    /// and gives back spare capacity of the page table and free lists.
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
            } else if m.free.capacity() > (m.free.len() * 4).max(64) {
                m.free.shrink_to_fit();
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

    #[inline]
    pub(crate) fn page_count(&self) -> usize {
        self.pages.len()
    }

    #[inline(always)]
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
    /// when `f` refuses a slot. Pages, holes, free lists and hints match.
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

    /// Asserts every invariant of the arena: occupancy and free lists per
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
            assert_eq!(m.bump as usize, live + m.free.len(), "{name}: page {p} bump = live + free");
            let mut listed = vec![false; PAGE_SIZE];
            for &s in &m.free {
                let s = s as usize;
                assert!(s < m.bump as usize && page[s].is_none() && !listed[s], "{name}: page {p} free slot {s}");
                listed[s] = true;
            }
            for (s, slot) in page.iter().enumerate() {
                assert_eq!(slot.is_some(), !listed[s] && s < m.bump as usize, "{name}: page {p} slot {s} occupancy");
                assert_eq!(slot.is_some(), is_alloc((p << PAGE_SHIFT) | s), "{name}: alloc bit of {p}:{s}");
            }
            live_total += live;
        }
        assert_eq!(live_total, self.live_total, "{name}: live total");
        assert_eq!(self.resident, self.pages.iter().filter(|p| p.is_some()).count(), "{name}: resident pages");
        assert!(!reclaimed || self.pages.last().is_none_or(Option::is_some), "{name}: no trailing hole");
        assert_eq!(self.alloc_hint, self.next_open_page(0), "{name}: alloc_hint is the lowest open page");
        assert_eq!(self.hole_hint, self.next_hole(0), "{name}: hole_hint is the lowest hole");
    }
}
