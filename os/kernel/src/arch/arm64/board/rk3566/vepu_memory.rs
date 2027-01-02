//! The memory that the CPU shares with the H.264 encoder and with the camera's capture, the one part of
//! `vepu_stream` and `csi_camera` that takes raw addresses.
use super::alloc_pinned_dma;
use crate::arch::arm64::mmu;
use core::{arch::asm, ptr, slice};
use rk3566_csi::{DteTable, PteTable, TableMemory, PAGE_SIZE};
use rk3566_vepu540::VepuDma;

const CACHE_LINE: usize = 64;

/// Uncached memory that stays the kernel's for good: nothing takes its pin back, also not this value's end. So a
/// device that could not be stopped still writes to memory that nobody else has.
pub struct PinnedMemory { va: u64, pa: u64, len: usize }

impl PinnedMemory {
    /// Zeroed, and on a page of its own.
    pub fn alloc(len: usize) -> Option<Self> { alloc_pinned_dma(len).map(|(va, pa)| Self { va, pa, len }) }

    /// For a picture's source, which the encoder only reads.
    pub fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: the mapping has `len` bytes, was zeroed, is never given back, and only this value leads there. It
        // is Normal memory, where any access is allowed. The encoder writes only to the memory that `Vepu` has
        // taken over, and so cannot be borrowed here.
        unsafe { slice::from_raw_parts_mut(self.va as *mut u8, self.len) }
    }

    /// For the page table of the camera's MMU, with its addresses on the bus: a page for the first level, and the
    /// others for the second. `None` if that is not what this memory holds.
    pub fn into_page_tables(self) -> Option<TableMemory<'static>> {
        let directory_physical = self.pa;
        // SAFETY: as for `bytes`, and for good, as this value, the only way there, ends here. The MMU only reads it.
        let bytes: &'static mut [u8] = unsafe { slice::from_raw_parts_mut(self.va as *mut u8, self.len) };
        let (first, others) = bytes.split_at_mut_checked(PAGE_SIZE as usize)?;
        // SAFETY (both): the tables are nothing but words, for which all bytes are valid.
        let (a, directory, b) = unsafe { first.align_to_mut::<DteTable>() };
        let (c, tables, d) = unsafe { others.align_to_mut::<PteTable>() };
        if [a, b, c, d].iter().any(|rest| !rest.is_empty()) { return None; }
        Some(TableMemory { directory: directory.first_mut()?, directory_physical, tables, tables_physical: directory_physical + u64::from(PAGE_SIZE) })
    }

    /// Copies what a device has written, through the CPU's caches: a whole frame is too long for uncached reads.
    /// `offset` and the length are whole cache lines. The device may write again meanwhile. Then the copy is of no
    /// use, and nothing else happens.
    pub fn read_from_device(&self, offset: usize, to: &mut [u8]) {
        let from = self.at(offset, to.len());
        assert!((from as usize | to.len()) % CACHE_LINE == 0, "{offset:#x} + {:#x} is not in whole cache lines", to.len());
        let cached = mmu::phys_to_virt(self.pa) + offset as u64;
        // No line of it is dirty: `alloc` has cleaned them, and since then the CPU writes only to the uncached mapping.
        // The lines that it may have fetched while the device wrote are dropped here.
        mmu::dcache_invalidate_range(cached, to.len());
        // SAFETY: the direct map has all of the kernel's memory, `at` has checked the range, and `to` is the caller's
        // own. No reference to the range exists, and any byte that a device may write meanwhile is valid.
        unsafe { ptr::copy_nonoverlapping(cached as *const u8, to.as_mut_ptr(), to.len()) }
    }

    fn at(&self, offset: usize, len: usize) -> *mut u8 {
        assert!(offset.checked_add(len).is_some_and(|end| end <= self.len), "{offset:#x} + {len:#x} is outside the encoder's memory");
        (self.va as usize + offset) as *mut u8
    }
}

// SAFETY (all accesses): `at` admits only what lies inside the mapping of `bytes`, and no reference to it exists
// meanwhile. The encoder's driver comes here only while the encoder is idle, and `csi_camera` not at all: it reads
// its frames with `read_from_device`.
impl VepuDma for PinnedMemory {
    fn bus(&self) -> u64 { self.pa }
    fn len(&self) -> usize { self.len }
    fn read(&self, offset: usize, to: &mut [u8]) { unsafe { ptr::copy_nonoverlapping(self.at(offset, to.len()), to.as_mut_ptr(), to.len()) } }
    fn fill(&mut self, offset: usize, len: usize, byte: u8) { unsafe { self.at(offset, len).write_bytes(byte, len) } }
    fn write(&mut self, offset: usize, from: &[u8]) { unsafe { ptr::copy_nonoverlapping(from.as_ptr(), self.at(offset, from.len()), from.len()) } }
    /// No cache has any of it. The driver's barrier ahead of the start orders the writes.
    fn clean(&mut self, _: usize, _: usize) {}
    /// Only keeps the next reads behind the one of the encoder's status.
    fn invalidate(&mut self, _: usize, _: usize) { barrier(); }
}

/// Completes all memory and register accesses so far before any later one.
pub fn barrier() {
    // SAFETY: a barrier changes no state of the program.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) }
}
