// SPDX-License-Identifier: MIT OR Apache-2.0
//! Host-only R570 allocation rehearsal (doc_id nvidia.gb202-gsp).
//! No firmware, PCI, MMIO or device submission. All mappings are write-back.
//! CPU translation checks cannot establish GPU visibility or cache policy.

use core::ops::Range;
use makepad_os_core::hal::PhysAddr;
use makepad_os_core::paging::{PTE_NX, PTE_PCD, PTE_PRESENT, PTE_PWT, PTE_USER, PTE_WRITABLE};

const PAGE: usize = 4096;
const FANOUT: usize = PAGE / 8;
const IMAGE_PAGES: usize = 63_541_248 / PAGE;
// One 2 MiB image chunk per leaf, followed by root, middle and leaf pages.
const ROOT: usize = IMAGE_PAGES.div_ceil(FANOUT);
const MIDDLE: usize = ROOT + 1;
const LEAVES: usize = MIDDLE + 1;
const EXTRA: usize = LEAVES + ROOT;
const OBJECTS: [usize; 11] = [
    200_704, 199_240, PAGE, 256, 80, // loader, FMC image, signature, WPR, FMC args
    PAGE, PAGE, 65_536, 65_536, 65_536, 129 * PAGE, // LibOS, RMARGS, logs, shared queues
];
const COUNT: usize = EXTRA + OBJECTS.len();

fn bytes(i: usize) -> usize {
    match i {
        0..ROOT => (IMAGE_PAGES - i * FANOUT).min(FANOUT) * PAGE,
        ROOT..EXTRA => PAGE,
        _ => OBJECTS[i - EXTRA],
    }
}

fn capacity(i: usize) -> u64 {
    bytes(i).max(PAGE).next_power_of_two() as u64
}

#[derive(Clone, Copy, Default)]
struct Block {
    va: u64,
    pa: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Stats {
    pages: usize,
    above_4g: usize,
}

fn check(blocks: &[Block; COUNT], fb: Range<u64>, mut translate: impl FnMut(u64) -> Option<(PhysAddr, u64, bool)>) -> Result<Stats, &'static str> {
    let mut stats = Stats::default();
    for (i, &Block { va, pa }) in blocks.iter().enumerate() {
        let len = capacity(i);
        let end = pa.checked_add(len).ok_or("physical extent overflow")?;
        let guard = va.checked_add(len).ok_or("virtual extent overflow")?;
        if pa == 0 || va == 0 || pa % len != 0 || va % len != 0 { return Err("misaligned block"); }
        if pa < fb.end && fb.start < end { return Err("framebuffer overlap"); }
        for (j, other) in blocks[..i].iter().enumerate() {
            if other.pa < end && pa < other.pa + capacity(j) { return Err("overlapping blocks"); }
        }
        if translate(guard).is_some() { return Err("mapped guard page"); }
        let required = PTE_PRESENT | PTE_WRITABLE | PTE_NX;
        for offset in (0..len).step_by(PAGE) {
            let Some((addr, flags, huge)) = translate(va + offset) else { return Err("missing page") };
            if huge || addr.0 != pa + offset || flags & (required | PTE_USER | PTE_PWT | PTE_PCD) != required {
                return Err("wrong translation or permissions");
            }
            stats.pages += 1;
        }
        stats.above_4g += usize::from(end > 1 << 32);
    }
    Ok(stats)
}

// Visit all three radix levels, including each unused slot, and put distinct
// guards at both ends of each payload and of its rounded allocation.
fn visit(blocks: &[Block; COUNT], mut word: impl FnMut(u64, u64)) {
    for (i, block) in blocks.iter().enumerate() {
        if (ROOT..EXTRA).contains(&i) {
            for slot in 0..FANOUT {
                let expected = match i {
                    ROOT if slot == 0 => blocks[MIDDLE].pa,
                    MIDDLE if slot < ROOT => blocks[LEAVES + slot].pa,
                    LEAVES..EXTRA if slot * PAGE < bytes(i - LEAVES) =>
                        blocks[i - LEAVES].pa + (slot * PAGE) as u64,
                    _ => 0,
                };
                word(block.va + (slot * 8) as u64, expected);
            }
        } else {
            let tag = 0xa57c_0000_0000_0000 | i as u64;
            word(block.va, tag);
            word(block.va + bytes(i) as u64 - 8, !tag);
            if capacity(i) > bytes(i) as u64 {
                word(block.va + capacity(i) - 8, tag.rotate_left(17));
            }
        }
    }
}

#[cfg(not(test))]
fn round(fb: Range<u64>) -> Result<Stats, &'static str> {
    use crate::mm::{dma, vmm};
    let mut blocks = [Block::default(); COUNT];
    let mut held = 0;
    let result = (|| {
        for (i, block) in blocks.iter_mut().enumerate() {
            let (va, pa) = dma::alloc(bytes(i), 0).map_err(|_| "host allocation unavailable")?;
            *block = Block { va, pa };
            held += 1;
        }
        let stats = check(&blocks, fb, vmm::translate)?;
        let mut valid = true;
        visit(&blocks, |va, value| {
            // SAFETY: check verified every mapping. visit supplies aligned words
            // within our private, zeroed blocks. No other owner has their addresses.
            unsafe {
                valid &= (va as *const u64).read_volatile() == 0;
                (va as *mut u64).write_volatile(value);
            }
        });
        visit(&blocks, |va, value| {
            // SAFETY: same checked words, still owned until the cleanup below.
            valid &= unsafe { (va as *const u64).read_volatile() } == value;
        });
        if !valid { return Err("zeroing, radix or guard mismatch"); }
        Ok(stats)
    })();
    // Even a partial allocation or failed check must release every block.
    let mut released = true;
    for (i, block) in blocks[..held].iter().enumerate() {
        released &= dma::free(block.va).is_ok();
        for off in (0..capacity(i)).step_by(PAGE) {
            released &= block.va.checked_add(off).is_some_and(|va| vmm::translate(va).is_none());
        }
    }
    if !released { return Err("release or unmap failed"); }
    result
}

#[cfg(not(test))]
pub(super) fn run(fb: &makepad_os_core::abi::FramebufferInfo) {
    use crate::mm;
    let result = (|| {
        let range = if fb.present == 0 { 0..0 } else {
            fb.phys_base..fb.phys_base.checked_add(fb.size).ok_or("framebuffer overflow")?
        };
        // The first allocation of each slot retains page tables for reuse.
        let first = round(range.clone())?;
        let free = mm::free_frames();
        let second = round(range)?;
        if mm::free_frames() != free { return Err("free frame count changed after warmup"); }
        Ok(alloc::format!("[gb202-host] PASS blocks {} pages {} above-4GiB blocks {}/{} radix and guards ok, reclaimed twice\n",
            COUNT, second.pages, first.above_4g, second.above_4g))
    })();
    super::console::ring_only(&result.unwrap_or_else(|why| alloc::format!("[gb202-host] FAIL {}\n", why)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r570_layout_preserves_high_words_and_stops_before_padding() {
        let blocks = core::array::from_fn(|i| Block { va: (i as u64 + 1) << 22, pa: (i as u64 + 1) << 34 });
        let translate = |va: u64| {
            let i = (va >> 22) as usize - 1;
            let off = va - blocks[i].va;
            (off < capacity(i)).then_some((PhysAddr(blocks[i].pa + off), PTE_PRESENT | PTE_WRITABLE | PTE_NX, false))
        };
        assert_eq!(check(&blocks, 0..0, translate), Ok(Stats { pages: 16_086, above_4g: 75 }));
        let mut mapped = 0;
        visit(&blocks, |va, value| {
            assert!(translate(va).is_some() && va % 8 == 0);
            if va >= blocks[LEAVES].va && va < blocks[EXTRA].va && value != 0 {
                assert_eq!(value, blocks[mapped / FANOUT].pa + (mapped % FANOUT * PAGE) as u64);
                mapped += 1;
            }
        });
        assert_eq!(mapped, 15_513);
        assert_eq!(check(&blocks, blocks[0].pa..blocks[0].pa + 1, translate), Err("framebuffer overlap"));
        assert_eq!(check(&blocks, 0..0, |_| None), Err("missing page"));
        assert_eq!(check(&blocks, 0..0, |_| translate(blocks[0].va)), Err("mapped guard page"));
        let truncated = |va| translate(va).map(|(pa, flags, huge)| (PhysAddr(pa.0 as u32 as u64), flags, huge));
        assert_eq!(check(&blocks, 0..0, truncated), Err("wrong translation or permissions"));
        let mut bad = blocks;
        bad[1].pa = blocks[0].pa;
        assert_eq!(check(&bad, 0..0, translate), Err("overlapping blocks"));
        bad[1].pa += PAGE as u64;
        assert_eq!(check(&bad, 0..0, translate), Err("misaligned block"));
        bad[1].pa = u64::MAX - capacity(1) + 1;
        assert_eq!(check(&bad, 0..0, translate), Err("physical extent overflow"));
    }
}
