//! O(1) buddy allocator for physical frames, for 4 KiB and 16 KiB granules.
//!
//! State is one byte per frame plus an intrusive doubly-linked free list per order whose nodes
//! live in the free blocks themselves (reached through `PhysNodeAccess`, so the same code runs
//! over the kernel's direct map and over a mock in host tests). Allocation finds the smallest
//! non-empty order with one `trailing_zeros`, pops in O(1) and splits; freeing coalesces with
//! O(1) unlinks. A block of order `k` always starts at a frame number that is a multiple of
//! `1 << k`.

use crate::abi::{PhysMemKind, PhysMemRegion};
use crate::hal::{HalError, PhysAddr};

pub const NONE_PFN: u32 = u32::MAX;
pub const STATE_ALLOC: u8 = 0xFF;
pub const STATE_TAIL: u8 = 0xFE;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuddyNode {
    pub prev: u32,
    pub next: u32,
}

pub trait PhysNodeAccess {
    /// # Safety
    /// `pfn` must be a free block head owned by the allocator.
    unsafe fn read_node(&self, pfn: usize, page_size: usize) -> BuddyNode;
    /// # Safety
    /// `pfn` must be a free block head owned by the allocator.
    unsafe fn write_node(&self, pfn: usize, page_size: usize, node: BuddyNode);
    /// # Safety
    /// The frames must be allocated to the caller.
    unsafe fn zero_frames(&self, pfn: usize, count: usize, page_size: usize);
}

pub struct BuddyAllocator<'a, const PAGE_SIZE: usize, const MAX_ORDER: usize> {
    free_heads: [u32; MAX_ORDER],
    free_bitmap: u32,
    /// Per frame: `0..MAX_ORDER` = head of a free block of that order, `STATE_ALLOC` = head of
    /// an allocated block, `STATE_TAIL` = anything else (block interior, never seeded).
    frame_state: &'a mut [u8],
    total_pfns: usize,
    free_frames: usize,
    total_usable: usize,
    min_usable_phys: u64,
}

impl<'a, const PAGE_SIZE: usize, const MAX_ORDER: usize> BuddyAllocator<'a, PAGE_SIZE, MAX_ORDER> {
    /// `frame_state` holds one byte per frame from physical address 0; frames beyond it do not
    /// exist for this allocator. Nothing below `min_usable_phys` is ever seeded.
    pub fn new(frame_state: &'a mut [u8], min_usable_phys: u64) -> Self {
        const { assert!((PAGE_SIZE == 4096 || PAGE_SIZE == 16384) && MAX_ORDER >= 1 && MAX_ORDER <= 32) };
        frame_state.fill(STATE_TAIL);
        let total_pfns = frame_state.len().min(NONE_PFN as usize);
        Self {
            free_heads: [NONE_PFN; MAX_ORDER],
            free_bitmap: 0,
            frame_state,
            total_pfns,
            free_frames: 0,
            total_usable: 0,
            min_usable_phys,
        }
    }

    pub fn free_frames(&self) -> usize {
        self.free_frames
    }
    pub fn total_usable_frames(&self) -> usize {
        self.total_usable
    }
    pub fn total_pfns(&self) -> usize {
        self.total_pfns
    }
    /// Number of free blocks of exactly `order` (walks that list; for tests and diagnostics).
    pub fn free_blocks_of_order(&self, access: &impl PhysNodeAccess, order: usize) -> usize {
        let mut n = 0;
        let mut pfn = self.free_heads[order];
        while pfn != NONE_PFN {
            n += 1;
            pfn = unsafe { access.read_node(pfn as usize, PAGE_SIZE) }.next;
        }
        n
    }
    /// The order of a 2 MiB block: 9 on 4 KiB frames, 7 on 16 KiB frames.
    pub const fn huge_2m_order() -> usize {
        ((2usize << 20) / PAGE_SIZE).trailing_zeros() as usize
    }

    fn push_free(&mut self, access: &impl PhysNodeAccess, pfn: usize, order: usize) {
        let head = self.free_heads[order];
        unsafe {
            access.write_node(pfn, PAGE_SIZE, BuddyNode { prev: NONE_PFN, next: head });
            if head != NONE_PFN {
                let mut h = access.read_node(head as usize, PAGE_SIZE);
                h.prev = pfn as u32;
                access.write_node(head as usize, PAGE_SIZE, h);
            }
        }
        self.free_heads[order] = pfn as u32;
        self.free_bitmap |= 1 << order;
        self.frame_state[pfn] = order as u8;
    }

    fn unlink(&mut self, access: &impl PhysNodeAccess, pfn: usize, order: usize) {
        unsafe {
            let node = access.read_node(pfn, PAGE_SIZE);
            if node.prev != NONE_PFN {
                let mut p = access.read_node(node.prev as usize, PAGE_SIZE);
                p.next = node.next;
                access.write_node(node.prev as usize, PAGE_SIZE, p);
            } else {
                self.free_heads[order] = node.next;
            }
            if node.next != NONE_PFN {
                let mut n = access.read_node(node.next as usize, PAGE_SIZE);
                n.prev = node.prev;
                access.write_node(node.next as usize, PAGE_SIZE, n);
            }
        }
        if self.free_heads[order] == NONE_PFN {
            self.free_bitmap &= !(1 << order);
        }
    }

    /// Splits the free block `(pfn, k)`, already unlinked, down to `order`, keeping the low half.
    fn split_to(&mut self, access: &impl PhysNodeAccess, pfn: usize, mut k: usize, order: usize) {
        while k > order {
            k -= 1;
            self.push_free(access, pfn + (1 << k), k);
        }
        self.frame_state[pfn] = STATE_ALLOC;
        self.free_frames -= 1 << order;
    }

    pub fn alloc_order(&mut self, access: &impl PhysNodeAccess, order: usize) -> Option<PhysAddr> {
        if order >= MAX_ORDER {
            return None;
        }
        let k = (self.free_bitmap & !((1u32 << order) - 1)).trailing_zeros() as usize;
        if k >= MAX_ORDER {
            return None;
        }
        let pfn = self.free_heads[k] as usize;
        self.unlink(access, pfn, k);
        self.split_to(access, pfn, k, order);
        Some(PhysAddr((pfn * PAGE_SIZE) as u64))
    }

    /// Like `alloc_order`, but the block ends at or below `limit_phys` (page tables a 32-bit
    /// `mov cr3` must reach). Walks the free lists, so it is for rare callers.
    pub fn alloc_order_below(&mut self, access: &impl PhysNodeAccess, order: usize, limit_phys: u64) -> Option<PhysAddr> {
        if order >= MAX_ORDER {
            return None;
        }
        for k in order..MAX_ORDER {
            let mut pfn = self.free_heads[k];
            while pfn != NONE_PFN {
                let p = pfn as usize;
                // Splitting keeps the low half, so the low end of this block is what counts.
                if ((p + (1 << order)) * PAGE_SIZE) as u64 <= limit_phys {
                    self.unlink(access, p, k);
                    self.split_to(access, p, k, order);
                    return Some(PhysAddr((p * PAGE_SIZE) as u64));
                }
                pfn = unsafe { access.read_node(p, PAGE_SIZE) }.next;
            }
        }
        None
    }

    /// Allocates exactly `frames` contiguous frames. Each is then an order-0 allocation of its
    /// own, freed one by one with `free_order(.., 0)`; the rest of the covering block goes
    /// straight back to the free lists.
    pub fn alloc_contiguous(&mut self, access: &impl PhysNodeAccess, frames: usize) -> Option<PhysAddr> {
        if frames == 0 {
            return None;
        }
        let order = frames.next_power_of_two().trailing_zeros() as usize;
        let base = self.alloc_order(access, order)?;
        let pfn = base.0 as usize / PAGE_SIZE;
        for f in pfn..pfn + frames {
            self.frame_state[f] = STATE_ALLOC;
        }
        let end = pfn + (1 << order);
        let mut cur = pfn + frames;
        while cur < end {
            let o = (cur.trailing_zeros() as usize).min((end - cur).ilog2() as usize).min(MAX_ORDER - 1);
            self.frame_state[cur] = STATE_ALLOC;
            let _ = self.free_order(access, PhysAddr((cur * PAGE_SIZE) as u64), o);
            cur += 1 << o;
        }
        Some(base)
    }

    pub fn free_order(&mut self, access: &impl PhysNodeAccess, phys: PhysAddr, order: usize) -> Result<(), HalError> {
        if order >= MAX_ORDER {
            return Err(HalError::InvalidArg);
        }
        if phys.0 % ((PAGE_SIZE as u64) << order) != 0 {
            return Err(HalError::UnalignedAddress);
        }
        let mut pfn = (phys.0 / PAGE_SIZE as u64) as usize;
        if pfn + (1 << order) > self.total_pfns {
            return Err(HalError::InvalidArg);
        }
        if self.frame_state[pfn] != STATE_ALLOC {
            return Err(HalError::InvalidArg); // double free, or not a block head
        }
        let mut cur_order = order;
        while cur_order + 1 < MAX_ORDER {
            let buddy = pfn ^ (1 << cur_order);
            if buddy + (1 << cur_order) <= self.total_pfns && self.frame_state[buddy] == cur_order as u8 {
                self.unlink(access, buddy, cur_order);
                self.frame_state[buddy] = STATE_TAIL;
                self.frame_state[pfn] = STATE_TAIL;
                pfn = pfn.min(buddy);
                cur_order += 1;
            } else {
                break;
            }
        }
        self.push_free(access, pfn, cur_order);
        self.free_frames += 1 << order;
        Ok(())
    }

    /// Seeds every `Usable` region, clipped against `[0, min_usable_phys)` and against each
    /// `(start, end)` in `reserved`. Returns the number of frames added.
    pub fn seed_usable_regions(&mut self, access: &impl PhysNodeAccess, regions: &[PhysMemRegion], reserved: &[(u64, u64)]) -> usize {
        let page = PAGE_SIZE as u64;
        let limit = self.total_pfns as u64 * page;
        let mut added = 0usize;
        for region in regions {
            if region.kind != PhysMemKind::Usable as u32 {
                continue;
            }
            let lo = region.base.max(self.min_usable_phys).div_ceil(page) * page;
            let hi = (region.base.saturating_add(region.len).min(limit) / page) * page;
            let mut cur = lo;
            while cur < hi {
                // Inside a reserved span: skip to its (page-rounded) end.
                let mut skipped = false;
                for &(rs, re) in reserved {
                    let rs = (rs / page) * page;
                    let re = re.div_ceil(page) * page;
                    if rs <= cur && cur < re {
                        cur = re;
                        skipped = true;
                        break;
                    }
                }
                if skipped {
                    continue;
                }
                // Free up to the next reserved span that starts above `cur`.
                let mut stop = hi;
                for &(rs, re) in reserved {
                    let rs = (rs / page) * page;
                    if re > rs && rs > cur && rs < stop {
                        stop = rs;
                    }
                }
                let mut pfn = (cur / page) as usize;
                let end_pfn = (stop / page) as usize;
                while pfn < end_pfn {
                    let align_order = if pfn == 0 { MAX_ORDER - 1 } else { pfn.trailing_zeros() as usize };
                    let order = align_order.min((end_pfn - pfn).ilog2() as usize).min(MAX_ORDER - 1);
                    self.frame_state[pfn] = STATE_ALLOC;
                    if self.free_order(access, PhysAddr(pfn as u64 * page), order).is_ok() {
                        added += 1 << order;
                    }
                    pfn += 1 << order;
                }
                cur = stop;
            }
        }
        self.total_usable += added;
        added
    }

    pub fn alloc_frame(&mut self, access: &impl PhysNodeAccess) -> Option<PhysAddr> {
        self.alloc_order(access, 0)
    }

    pub fn alloc_zeroed_frame(&mut self, access: &impl PhysNodeAccess) -> Option<PhysAddr> {
        let pa = self.alloc_order(access, 0)?;
        unsafe { access.zero_frames(pa.0 as usize / PAGE_SIZE, 1, PAGE_SIZE) };
        Some(pa)
    }

    pub fn alloc_huge_2m(&mut self, access: &impl PhysNodeAccess) -> Option<PhysAddr> {
        self.alloc_order(access, Self::huge_2m_order())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::{Cell, RefCell};
    use std::collections::BTreeMap;
    use std::vec;
    use std::vec::Vec;

    /// Free-list nodes kept beside the "physical memory" instead of in it.
    #[derive(Default)]
    struct MockAccess {
        nodes: RefCell<BTreeMap<usize, BuddyNode>>,
        zeroed: Cell<usize>,
    }

    impl PhysNodeAccess for MockAccess {
        unsafe fn read_node(&self, pfn: usize, _page_size: usize) -> BuddyNode {
            *self.nodes.borrow().get(&pfn).expect("read of a node that was never written")
        }
        unsafe fn write_node(&self, pfn: usize, _page_size: usize, node: BuddyNode) {
            self.nodes.borrow_mut().insert(pfn, node);
        }
        unsafe fn zero_frames(&self, _pfn: usize, count: usize, _page_size: usize) {
            self.zeroed.set(self.zeroed.get() + count);
        }
    }

    #[test]
    fn buddy_4k_alloc_split_coalesce_and_2m_huge() {
        const FRAMES: usize = (16 << 20) / 4096;
        let mut state = vec![0u8; FRAMES];
        let access = MockAccess::default();
        let mut buddy = BuddyAllocator::<4096, 12>::new(&mut state, 0);
        let regions = [
            PhysMemRegion::new(0, 16 << 20, PhysMemKind::Usable),
            PhysMemRegion::new(16 << 20, 16 << 20, PhysMemKind::Reserved),
        ];
        assert_eq!(buddy.seed_usable_regions(&access, &regions, &[]), FRAMES, "only the usable region is seeded");
        assert_eq!(buddy.free_frames(), FRAMES);
        assert_eq!(buddy.free_blocks_of_order(&access, 11), 2, "16 MiB seeds as two 8 MiB blocks");

        // Orders 0..=9: each block is aligned to its own size, order 9 is 2 MiB.
        let mut held: Vec<(PhysAddr, usize)> = Vec::new();
        for order in 0..=9usize {
            let pa = buddy.alloc_order(&access, order).expect("alloc");
            assert_eq!(pa.0 % (4096u64 << order), 0, "order {order} block is aligned to its size");
            held.push((pa, order));
        }
        assert_eq!(BuddyAllocator::<4096, 12>::huge_2m_order(), 9);
        let huge = buddy.alloc_huge_2m(&access).expect("2 MiB block");
        assert_eq!(huge.0 % (2 << 20), 0, "a huge block is 2 MiB-aligned");
        held.push((huge, 9));
        let zeroed = buddy.alloc_zeroed_frame(&access).expect("zeroed frame");
        assert_eq!(access.zeroed.get(), 1, "alloc_zeroed_frame zeroes one frame");
        held.push((zeroed, 0));
        let used: usize = held.iter().map(|&(_, o)| 1usize << o).sum();
        assert_eq!(buddy.free_frames(), FRAMES - used);

        // No two blocks overlap.
        let mut spans: Vec<(u64, u64)> = held.iter().map(|&(p, o)| (p.0, p.0 + (4096u64 << o))).collect();
        spans.sort();
        assert!(spans.windows(2).all(|w| w[0].1 <= w[1].0), "allocated blocks are disjoint");

        // Free in a scrambled order: everything coalesces back to two maximal blocks.
        let order_of_free = [7usize, 2, 10, 0, 5, 11, 3, 9, 1, 8, 4, 6];
        for &i in &order_of_free {
            let (pa, o) = held[i];
            assert_eq!(buddy.free_order(&access, pa, o), Ok(()));
        }
        assert_eq!(buddy.free_frames(), FRAMES, "every frame is free again");
        assert_eq!(buddy.free_blocks_of_order(&access, 11), 2, "the frames coalesced into maximal blocks");
        for order in 0..11 {
            assert_eq!(buddy.free_blocks_of_order(&access, order), 0, "no fragment left at order {order}");
        }

        // Double free, misaligned free and out-of-range free are refused.
        let pa = buddy.alloc_order(&access, 3).unwrap();
        assert_eq!(buddy.free_order(&access, pa, 3), Ok(()));
        assert_eq!(buddy.free_order(&access, pa, 3), Err(HalError::InvalidArg), "double free is refused");
        assert_eq!(buddy.free_order(&access, PhysAddr(0x1800), 0), Err(HalError::UnalignedAddress));
        assert_eq!(buddy.free_order(&access, PhysAddr(64 << 20), 0), Err(HalError::InvalidArg));

        // An exact contiguous run: only its frames stay allocated, and each frees on its own.
        let run = buddy.alloc_contiguous(&access, 37).expect("contiguous run");
        assert_eq!(buddy.free_frames(), FRAMES - 37, "the unused tail of the covering block is returned");
        for f in 0..37u64 {
            assert_eq!(buddy.free_order(&access, PhysAddr(run.0 + f * 4096), 0), Ok(()));
        }
        assert_eq!(buddy.free_frames(), FRAMES);
        assert_eq!(buddy.free_blocks_of_order(&access, 11), 2);

        // A bounded allocation stays below its limit even when the low memory is taken.
        let a = buddy.alloc_order(&access, 11).unwrap();
        let b = buddy.alloc_order(&access, 11).unwrap();
        assert_eq!((a.0.min(b.0), a.0.max(b.0)), (0, 8 << 20), "the two 8 MiB blocks");
        buddy.free_order(&access, PhysAddr(8 << 20), 11).unwrap();
        let high = buddy.alloc_order_below(&access, 5, 16 << 20).expect("block below 16 MiB");
        assert!(high.0 >= 8 << 20 && high.0 + (4096 << 5) <= 16 << 20);
        assert_eq!(buddy.alloc_order_below(&access, 5, 8 << 20), None, "nothing is free below 8 MiB");
    }

    #[test]
    fn buddy_16k_apple_silicon_granule_and_reservations() {
        const PAGE: u64 = 16384;
        const FRAMES: usize = (64 << 20) / PAGE as usize;
        let mut state = vec![0u8; FRAMES];
        let access = MockAccess::default();
        let mut buddy = BuddyAllocator::<16384, 12>::new(&mut state, PAGE);
        let regions = [PhysMemRegion::new(0, 64 << 20, PhysMemKind::Usable)];
        // Kernel image, framebuffer and ACPI tables; ends are deliberately not page-aligned.
        let reserved = [(0x0020_0000u64, 0x0052_1234u64), (0x0200_0000, 0x0280_0000), (0x03F0_0100, 0x03F0_9000)];
        let seeded = buddy.seed_usable_regions(&access, &regions, &reserved);
        let reserved_frames: usize = reserved.iter().map(|&(s, e)| (e.div_ceil(PAGE) - s / PAGE) as usize).sum();
        assert_eq!(seeded, FRAMES - 1 - reserved_frames, "everything but frame 0 and the reserved holes is seeded");
        assert_eq!(buddy.free_frames(), seeded);
        assert_eq!(BuddyAllocator::<16384, 12>::huge_2m_order(), 7, "2 MiB is order 7 on 16 KiB frames");

        let overlaps_reserved = |pa: u64, order: usize| {
            let end = pa + (PAGE << order);
            pa < PAGE || reserved.iter().any(|&(s, e)| pa < e.div_ceil(PAGE) * PAGE && (s / PAGE) * PAGE < end)
        };

        // 500 random allocs and frees (fixed-seed LCG), then free the rest.
        let mut rng = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (rng >> 33) as usize
        };
        let mut held: Vec<(PhysAddr, usize)> = Vec::new();
        for _ in 0..500 {
            if held.is_empty() || next() % 3 != 0 {
                let order = next() % 8;
                if let Some(pa) = buddy.alloc_order(&access, order) {
                    assert_eq!(pa.0 % (PAGE << order), 0, "block is aligned to its size");
                    assert!(!overlaps_reserved(pa.0, order), "block {:#x} order {order} overlaps a reserved hole", pa.0);
                    held.push((pa, order));
                }
            } else {
                let (pa, order) = held.swap_remove(next() % held.len());
                assert_eq!(buddy.free_order(&access, pa, order), Ok(()));
            }
            let used: usize = held.iter().map(|&(_, o)| 1usize << o).sum();
            assert_eq!(buddy.free_frames(), seeded - used, "frames are conserved after every operation");
        }
        for (pa, order) in held.drain(..) {
            assert_eq!(buddy.free_order(&access, pa, order), Ok(()));
        }
        assert_eq!(buddy.free_frames(), seeded, "all frames are back");
        assert_eq!(buddy.total_usable_frames(), seeded);
    }
}
