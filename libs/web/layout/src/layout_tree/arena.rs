#![forbid(unsafe_code)]
//! Paged generational slots for layout boxes.
//!
//! A slot is handed out again only with a higher generation, so a [`LayoutBoxId`] kept past
//! its box's removal never names the slot's next occupant. Slots live in fixed pages; a page
//! whose last box goes is given back to the allocator, and new boxes fill the lowest open
//! page first so that high pages drain. A re-created page starts every slot at the highest
//! generation any released page reached, which keeps generations rising per slot without
//! remembering each released slot. A slot whose generation would wrap is retired for good,
//! and a page holding one is never released.
//!
//! Cost: lookups and freeing are O(1); allocating skips one word per 64 full pages below the
//! lowest open one.

use makepad_web_types::LayoutBoxId;

/// Slots per page.
pub(crate) const PAGE_SLOTS: u32 = 256;
/// Slots stay below this so a slot index never collides with an engine id's generated range.
pub(crate) const MAX_SLOTS: u32 = 1 << 31;
const NO_FREE: u32 = u32::MAX;

/// A set of page indices, one bit each.
#[derive(Default)]
struct PageSet {
    words: Vec<u64>,
    /// No word below this one has a bit set.
    first: usize,
}

impl PageSet {
    fn first(&mut self) -> Option<u32> {
        while let Some(&word) = self.words.get(self.first) {
            if word != 0 { return Some(self.first as u32 * 64 + word.trailing_zeros()) }
            self.first += 1;
        }
        None
    }

    fn insert(&mut self, page: u32) {
        let word = page as usize / 64;
        if word >= self.words.len() { self.words.resize(word + 1, 0); }
        self.words[word] |= 1 << (page % 64);
        self.first = self.first.min(word);
    }

    fn remove(&mut self, page: u32) {
        if let Some(word) = self.words.get_mut(page as usize / 64) { *word &= !(1 << (page % 64)); }
    }

    /// Drops the storage of pages from `pages` on, none of which is in the set.
    fn truncate(&mut self, pages: usize) {
        self.words.truncate(pages.div_ceil(64));
        self.first = self.first.min(self.words.len());
    }
}

#[test]
fn a_page_set_finds_its_lowest_page_across_words() {
    let mut set = PageSet::default();
    assert_eq!(set.first(), None);
    for page in [200, 64, 63, 5] { set.insert(page); }
    set.remove(1000);
    for page in [5, 63, 64] {
        assert_eq!(set.first(), Some(page));
        set.remove(page);
    }
    assert_eq!(set.first(), Some(200));
    set.insert(7);
    assert_eq!(set.first(), Some(7), "a lower page comes first again");
    for page in [7, 200] { set.remove(page); }
    assert_eq!(set.first(), None);
    set.truncate(65);
    assert_eq!(set.words.len(), 2);
    set.insert(64);
    assert_eq!(set.first(), Some(64));
}

#[test]
fn boxes_fill_the_lowest_open_page_and_released_pages_come_back_lowest_first() {
    struct Gen(u32);
    impl Occupant for Gen {
        fn gen(&self) -> u32 { self.0 }
    }
    let pages = 70;
    let mut arena = Arena::new(0);
    let ids: Vec<LayoutBoxId> = (0..pages * PAGE_SLOTS).map(|_| arena.alloc(Gen).unwrap()).collect();
    let page = |n: u32| &ids[(n * PAGE_SLOTS) as usize..((n + 1) * PAGE_SLOTS) as usize];
    for n in [66, 3] { arena.free(page(n)[9]); }
    assert_eq!(arena.alloc(Gen).unwrap().slot, 3 * PAGE_SLOTS + 9);
    assert_eq!(arena.alloc(Gen).unwrap().slot, 66 * PAGE_SLOTS + 9);
    for n in [65, 2] { for &id in page(n) { arena.free(id); } }
    assert_eq!(arena.pages_held() as u32, pages - 2);
    for n in [2, 65, pages] {
        for i in 0..PAGE_SLOTS { assert_eq!(arena.alloc(Gen).unwrap().slot, n * PAGE_SLOTS + i); }
    }
    assert!(ids[(2 * PAGE_SLOTS) as usize..][..256].iter().all(|&id| arena.get(id).is_none()));
}

/// What a live slot holds: it keeps its own generation.
pub(crate) trait Occupant {
    fn gen(&self) -> u32;
}

pub(crate) enum Slot<T> {
    Live(T),
    /// `gen` is the generation the next occupant takes.
    Vacant { gen: u32, next_free: u32 },
    /// Never handed out: reserved, or its generation is spent.
    Retired,
}

struct Page<T> {
    slots: Box<[Slot<T>]>,
    live: u32,
    free: u32,
    retired: bool,
}

pub(crate) struct Arena<T> {
    pages: Vec<Option<Page<T>>>,
    /// Live pages with a vacant slot.
    open: PageSet,
    /// Page indices below `pages.len()` whose storage was given back.
    released: PageSet,
    /// The generation every slot of a re-created page starts at.
    floor: u32,
    live: usize,
    reserved: u32,
}

impl<T: Occupant> Arena<T> {
    /// An arena whose first `reserved` slots are never handed out.
    pub fn new(reserved: u32) -> Self {
        assert!(reserved < PAGE_SLOTS);
        Self { pages: Vec::new(), open: PageSet::default(), released: PageSet::default(), floor: 0, live: 0, reserved }
    }

    pub fn live(&self) -> usize {
        self.live
    }

    /// Pages holding storage.
    pub fn pages_held(&self) -> usize {
        self.pages.iter().filter(|p| p.is_some()).count()
    }

    /// Bytes of slot storage held.
    pub fn bytes(&self) -> usize {
        self.pages_held() * PAGE_SLOTS as usize * std::mem::size_of::<Slot<T>>()
            + self.pages.capacity() * std::mem::size_of::<Option<Page<T>>>()
    }

    /// One past the highest slot index storage exists for.
    pub fn slot_bound(&self) -> u32 {
        self.pages.len() as u32 * PAGE_SLOTS
    }

    /// Stores the value `make` builds from its generation. `None` when every slot is in use.
    pub fn alloc(&mut self, make: impl FnOnce(u32) -> T) -> Option<LayoutBoxId> {
        let page = if let Some(p) = self.open.first() {
            p
        } else if let Some(p) = self.released.first() {
            self.released.remove(p);
            self.pages[p as usize] = Some(self.fresh_page(p));
            self.open.insert(p);
            p
        } else {
            let p = self.pages.len() as u32;
            if (p + 1).checked_mul(PAGE_SLOTS).is_none_or(|end| end > MAX_SLOTS) { return None }
            let page = self.fresh_page(p);
            self.pages.push(Some(page));
            self.open.insert(p);
            p
        };
        let held = self.pages[page as usize].as_mut().expect("open page holds storage");
        let index = held.free;
        let Slot::Vacant { gen, next_free } = held.slots[index as usize] else { unreachable!("free list holds vacant slots") };
        held.free = next_free;
        held.live += 1;
        let value = make(gen);
        debug_assert_eq!(value.gen(), gen);
        held.slots[index as usize] = Slot::Live(value);
        if held.free == NO_FREE {
            self.open.remove(page);
        }
        self.live += 1;
        Some(LayoutBoxId { slot: page * PAGE_SLOTS + index, gen })
    }

    fn fresh_page(&self, page: u32) -> Page<T> {
        let first = if page == 0 { self.reserved } else { 0 };
        let mut slots = Vec::with_capacity(PAGE_SLOTS as usize);
        for i in 0..PAGE_SLOTS {
            slots.push(if i < first {
                Slot::Retired
            } else {
                Slot::Vacant { gen: self.floor, next_free: if i + 1 < PAGE_SLOTS { i + 1 } else { NO_FREE } }
            });
        }
        Page { slots: slots.into_boxed_slice(), live: 0, free: if first < PAGE_SLOTS { first } else { NO_FREE }, retired: false }
    }

    /// Takes the value out of a live slot. The slot's next occupant gets a higher generation.
    pub fn free(&mut self, id: LayoutBoxId) -> Option<T> {
        let (page, index) = split(id.slot);
        let held = self.pages.get_mut(page as usize)?.as_mut()?;
        let slot = &mut held.slots[index as usize];
        if !matches!(slot, Slot::Live(v) if v.gen() == id.gen) { return None }
        let next = match id.gen.checked_add(1) {
            Some(gen) => Slot::Vacant { gen, next_free: held.free },
            None => Slot::Retired,
        };
        let Slot::Live(value) = std::mem::replace(slot, next) else { unreachable!() };
        if matches!(held.slots[index as usize], Slot::Vacant { .. }) {
            if held.free == NO_FREE { self.open.insert(page); }
            held.free = index;
        } else {
            held.retired = true;
        }
        held.live -= 1;
        self.live -= 1;
        if held.live == 0 && !held.retired && !(page == 0 && self.reserved > 0) {
            self.release(page);
        }
        Some(value)
    }

    fn release(&mut self, page: u32) {
        let held = self.pages[page as usize].take().expect("released page holds storage");
        for slot in held.slots.iter() {
            if let Slot::Vacant { gen, .. } = slot {
                self.floor = self.floor.max(*gen);
            }
        }
        self.open.remove(page);
        self.released.insert(page);
        while matches!(self.pages.last(), Some(None)) {
            self.pages.pop();
            self.released.remove(self.pages.len() as u32);
        }
        self.open.truncate(self.pages.len());
        self.released.truncate(self.pages.len());
        if self.pages.capacity() > 2 * self.pages.len() + 8 {
            self.pages.shrink_to_fit();
        }
    }

    pub fn get(&self, id: LayoutBoxId) -> Option<&T> {
        self.at(id.slot).filter(|v| v.gen() == id.gen)
    }

    pub fn get_mut(&mut self, id: LayoutBoxId) -> Option<&mut T> {
        self.at_mut(id.slot).filter(|v| v.gen() == id.gen)
    }

    /// The live value in a slot, whatever its generation.
    pub fn at(&self, slot: u32) -> Option<&T> {
        let (page, index) = split(slot);
        match &self.pages.get(page as usize)?.as_ref()?.slots[index as usize] {
            Slot::Live(v) => Some(v),
            _ => None,
        }
    }

    pub fn at_mut(&mut self, slot: u32) -> Option<&mut T> {
        let (page, index) = split(slot);
        match &mut self.pages.get_mut(page as usize)?.as_mut()?.slots[index as usize] {
            Slot::Live(v) => Some(v),
            _ => None,
        }
    }

    /// The id of the live value in `slot`.
    pub fn id_at(&self, slot: u32) -> Option<LayoutBoxId> {
        self.at(slot).map(|v| LayoutBoxId { slot, gen: v.gen() })
    }
}

fn split(slot: u32) -> (u32, u32) {
    (slot / PAGE_SLOTS, slot % PAGE_SLOTS)
}
