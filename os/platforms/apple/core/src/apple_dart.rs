//! T8110 stage-1 DMA mapping. The caller owns the physical pages and MMIO.
//! The containing crate is `#![no_std]`.
#![forbid(unsafe_code)]

use crate::apple_silicon::{ENTRIES_PER_16K_TABLE, PAGE_SIZE_16K};
use makepad_os_core::hal::HalError;

pub const PARAMS1: u32 = 0x00;
pub const PARAMS2: u32 = 0x04;
pub const PARAMS3: u32 = 0x08;
pub const PARAMS4: u32 = 0x0c;
pub const ERROR: u32 = 0x100;
pub const ERROR_MASK: u32 = 0x104;
pub const ERROR_ADDR_LO: u32 = 0x170;
pub const ERROR_ADDR_HI: u32 = 0x174;
pub const PROTECT: u32 = 0x200;
pub const TLB_CMD: u32 = 0x80;
pub const TLB_BUSY: u32 = 1 << 31;
pub const ENABLE_STREAMS: u32 = 0xc00;
pub const DISABLE_STREAMS: u32 = 0xc20;
pub const TCR_TRANSLATE: u32 = 1 << 0;
/// Select root -> middle -> leaves for a 37..=47-bit address space.
pub const TCR_THREE_LEVEL: u32 = 1 << 3;
/// Translate, bypass DART, bypass DAPF, and three-table walk.
pub const TCR_MASK: u32 = 0xf;
/// Valid bit (0) and 28-bit 16 KiB PFN (bits 29:2). Bits 1 and 31:30 are reserved.
pub const TTBR_READBACK_MASK: u32 = 0x3fff_fffd;

pub const fn address_widths(params3: u32) -> (u8, u8) {
    (((params3 >> 24) & 63) as u8, ((params3 >> 16) & 63) as u8)
}
pub const fn tcr(sid: u8) -> u32 {
    0x1000 + 4 * sid as u32
}
pub const fn ttbr(sid: u8) -> u32 {
    0x1400 + 4 * sid as u32
}
pub const fn flush_sid(sid: u8) -> u32 {
    1 << 8 | sid as u32
}
/// Register offset from ENABLE_STREAMS or DISABLE_STREAMS, and the one stream bit.
pub const fn stream_bit(sid: u8) -> (u32, u32) {
    (4 * (sid as u32 / 32), 1 << (sid % 32))
}

const PAGE: u64 = PAGE_SIZE_16K as u64;
const PA_LIMIT: u64 = 1 << 42;
pub const DMA_SLAB_BYTES: usize = 4 * PAGE_SIZE_16K;
/// The slab's first IOVA. Page 0 stays unmapped, so a NULL DMA address faults in the DART
/// (`dart-usb0`'s `vm-base` likewise starts one page in).
pub const DMA_IOVA_BASE: u32 = PAGE_SIZE_16K as u32;
pub const T8132_USB_VM_BASE: u64 = 0x0000_0100_0000_4000;
pub const EVENT_RING_IOVA: u32 = DMA_IOVA_BASE;
pub const TRB_RING_IOVA: u32 = DMA_IOVA_BASE + 4096;
pub const BOUNCE_IOVA: u32 = DMA_IOVA_BASE + 8192;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DartError {
    Alignment,
    AddressWidth,
    Overlap,
    Subpage,
}

fn end(pa: u64, size: u64) -> Result<u64, DartError> {
    if pa % PAGE != 0 {
        return Err(DartError::Alignment);
    }
    pa.checked_add(size).filter(|&v| v <= PA_LIMIT).ok_or(DartError::AddressWidth)
}

pub fn ttbr_value(root_pa: u64) -> Result<u32, DartError> {
    end(root_pa, PAGE)?;
    Ok(((root_pa >> 14) as u32) << 2 | 1)
}

/// T8110 translation mode paired with the root selected by `ttbr_for_va_bits`.
pub const fn tcr_for_va_bits(va_bits: u8) -> Result<u32, DartError> {
    match va_bits {
        1..=36 => Ok(TCR_TRANSLATE),
        37..=47 => Ok(TCR_TRANSLATE | TCR_THREE_LEVEL),
        _ => Err(DartError::AddressWidth),
    }
}

/// TTBR for a two-table (1..=36 bits) or three-table (37..=47 bits) walk.
pub fn ttbr_for_va_bits(tables_pa: u64, va_bits: u8) -> Result<u32, DartError> {
    let offset = match va_bits {
        1..=36 => 2 * PAGE,
        37..=47 => PAGE,
        _ => return Err(DartError::AddressWidth),
    };
    ttbr_value(tables_pa.checked_add(offset).ok_or(DartError::AddressWidth)?)
}

/// Inclusive bounds in units of four bytes.
pub fn leaf_descriptor(pa: u64, first: u16, last: u16) -> Result<u64, DartError> {
    end(pa, PAGE)?;
    if first > last || last > 0xfff {
        return Err(DartError::Subpage);
    }
    Ok((u64::from(first) << 52) | (u64::from(last) << 40) | (pa >> 4) | 1)
}

#[repr(C, align(16384))]
pub struct DartTables {
    pub l0: [u64; ENTRIES_PER_16K_TABLE],
    pub root: [u64; ENTRIES_PER_16K_TABLE],
    pub middle: [u64; ENTRIES_PER_16K_TABLE],
    pub leaves: [u64; ENTRIES_PER_16K_TABLE],
}

impl DartTables {
    pub const EMPTY: Self = Self {
        l0: [0; ENTRIES_PER_16K_TABLE],
        root: [0; ENTRIES_PER_16K_TABLE],
        middle: [0; ENTRIES_PER_16K_TABLE],
        leaves: [0; ENTRIES_PER_16K_TABLE],
    };

    /// Build in quiescent, physically contiguous table storage, the slab at IOVA
    /// `DMA_IOVA_BASE..DMA_IOVA_BASE + DMA_SLAB_BYTES` (leaves 1..5). On success the
    /// caller publishes the tables before installing the returned three-level TTBR
    /// or the TTBR selected by `ttbr_for_va_bits`.
    pub fn map_dma_slab(&mut self, tables_pa: u64, slab_pa: u64) -> Result<u32, DartError> {
        self.map_dma_slab_at(tables_pa, slab_pa, u64::from(DMA_IOVA_BASE), 42)
    }

    /// Map the four slab pages along a single path in quiescent table storage.
    pub fn map_dma_slab_at(&mut self, tables_pa: u64, slab_pa: u64, iova_base: u64, va_bits: u8) -> Result<u32, DartError> {
        let table_end = end(tables_pa, 4 * PAGE)?;
        let slab_end = end(slab_pa, DMA_SLAB_BYTES as u64)?;
        if tables_pa < slab_end && slab_pa < table_end {
            return Err(DartError::Overlap);
        }
        if !(32..=47).contains(&va_bits) {
            return Err(DartError::AddressWidth);
        }
        if iova_base < PAGE || iova_base % PAGE != 0 {
            return Err(DartError::Alignment);
        }
        let iova_end = iova_base.checked_add(DMA_SLAB_BYTES as u64).ok_or(DartError::AddressWidth)?;
        if iova_end > (1u64 << va_bits) || (iova_base >> 25) != ((iova_end - 1) >> 25) {
            return Err(DartError::AddressWidth);
        }
        let ttbr = ttbr_for_va_bits(tables_pa, va_bits)?;
        self.leaves.fill(0);
        let first = ((iova_base >> 14) & 0x7ff) as usize;
        for (page, entry) in self.leaves[first..first + 4].iter_mut().enumerate() {
            *entry = leaf_descriptor(slab_pa + page as u64 * PAGE, 0, 0xfff)?.to_le();
        }
        self.middle.fill(0);
        self.middle[((iova_base >> 25) & 0x7ff) as usize] = (((tables_pa + 3 * PAGE) >> 4) | 1).to_le();
        self.root.fill(0);
        self.root[((iova_base >> 36) & 0x7ff) as usize] = (((tables_pa + 2 * PAGE) >> 4) | 1).to_le();
        self.l0.fill(0);
        self.l0[0] = (((tables_pa + PAGE) >> 4) | 1).to_le();
        Ok(ttbr)
    }
}

/// Safe IOMMU seam consumed by Apple Silicon media/device drivers (`apple_ave`, `apple_avd`,
/// `apple_scaler`, ...). The kernel binds this directly to `apple_dart::Dart`.
pub trait DartStreamMapper {
    fn map_range(&mut self, sid: u8, iova: u64, pa: u64, len: usize, read: bool, write: bool) -> Result<(), HalError>;
    fn unmap_range(&mut self, sid: u8, iova: u64, len: usize) -> Result<(), HalError>;
    fn enable_stream(&mut self, sid: u8) -> Result<(), HalError>;
    fn set_bypass(&mut self, sid: u8) -> Result<(), HalError>;
    fn remap_stream(&mut self, src_sid: u8, dst_sid: u8) -> Result<(), HalError>;
}

/// Allocation-free 16 KiB-aligned IOVA bump allocator for a DART stream's `[vm_base, vm_base + vm_size)`
/// address space, keeping page 0 unmapped and skipping reserved firmware remap ranges (e.g. `AVE`
/// `__TEXT`/`__DATA` at `0x100_0000_0000`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IovaAllocator {
    base: u64,
    limit: u64,
    cursor: u64,
    reserved: [(u64, u64); 4],
    reserved_count: usize,
}

impl IovaAllocator {
    pub const fn new(vm_base: u64, vm_size: u64) -> Self {
        let start = if vm_base < PAGE { PAGE } else { (vm_base + PAGE - 1) & !(PAGE - 1) };
        let end = vm_base.saturating_add(vm_size) & !(PAGE - 1);
        Self { base: start, limit: end, cursor: start, reserved: [(0, 0); 4], reserved_count: 0 }
    }

    /// Reserves an IOVA window (such as pre-loaded firmware `__TEXT`/`__DATA`) so dynamic DMA
    /// allocations never overlap it.
    pub fn reserve(&mut self, iova: u64, len: u64) -> Result<(), DartError> {
        if len == 0 {
            return Ok(());
        }
        if self.reserved_count >= self.reserved.len() {
            return Err(DartError::Overlap);
        }
        let start = iova & !(PAGE - 1);
        let end = iova.checked_add(len).ok_or(DartError::AddressWidth)?.next_multiple_of(PAGE);
        self.reserved[self.reserved_count] = (start, end);
        self.reserved_count += 1;
        Ok(())
    }

    pub const fn base(&self) -> u64 {
        self.base
    }

    pub const fn limit(&self) -> u64 {
        self.limit
    }

    /// Allocates a 16 KiB-aligned IOVA span of `len` bytes (rounded up to a 16 KiB multiple),
    /// with one 16 KiB unmapped guard page between allocations so overruns fault cleanly in DART.
    pub fn alloc(&mut self, len: usize) -> Result<u64, DartError> {
        if len == 0 {
            return Err(DartError::Alignment);
        }
        let span = (len as u64).next_multiple_of(PAGE);
        let mut cand = self.cursor;
        loop {
            let end = cand.checked_add(span).ok_or(DartError::AddressWidth)?;
            if end > self.limit {
                return Err(DartError::AddressWidth);
            }
            let mut bumped = false;
            for &(r_start, r_end) in &self.reserved[..self.reserved_count] {
                if cand < r_end && r_start < end {
                    cand = r_end.next_multiple_of(PAGE);
                    bumped = true;
                    break;
                }
            }
            if !bumped {
                self.cursor = end.saturating_add(PAGE);
                return Ok(cand);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn t8110_three_level_16k_table_and_subpage_bounds() {
        let mut t = DartTables::EMPTY;
        let root = 0x8_0300_8000;
        let slab = PA_LIMIT - DMA_SLAB_BYTES as u64;
        t.leaves.fill(u64::MAX);
        t.l0.fill(u64::MAX);
        assert_eq!(t.map_dma_slab(root, slab), Ok((((root + PAGE) >> 14) << 2) as u32 | 1));
        assert_eq!(core::mem::size_of::<DartTables>(), 4 * PAGE_SIZE_16K);
        assert_eq!(u64::from_le(t.l0[0]), ((root + PAGE) >> 4) | 1);
        assert_eq!(u64::from_le(t.root[0]), ((root + 2 * PAGE) >> 4) | 1);
        assert_eq!(u64::from_le(t.middle[0]), ((root + 3 * PAGE) >> 4) | 1);
        assert!(t.middle[1..].iter().chain(&t.root[1..]).chain(&t.l0[1..]).all(|&x| x == 0), "one path to the leaf table");
        assert_eq!(u64::from_le(t.leaves[4]) & ((1 << 38) - 1) & !0x3ff, (slab + 3 * PAGE) >> 4, "last slab page, PA at the 42-bit limit");
        assert_eq!(stream_bit(37), (4, 32));
        assert_eq!(leaf_descriptor(0, 1, 0xffe), Ok((1 << 52) | (0xffe << 40) | 1));
        assert_eq!(leaf_descriptor(0, 9, 8), Err(DartError::Subpage));
        assert_eq!(leaf_descriptor(0, 0, 0x1000), Err(DartError::Subpage));
        assert_eq!(t.map_dma_slab(root, root + PAGE), Err(DartError::Overlap));
        assert_eq!(t.map_dma_slab(root, root + 3 * PAGE), Err(DartError::Overlap));
        assert_eq!(t.map_dma_slab(root, slab + PAGE), Err(DartError::AddressWidth));
        assert_eq!(t.map_dma_slab(PA_LIMIT - PAGE, slab), Err(DartError::AddressWidth));
        assert_eq!(t.map_dma_slab(root + 4, slab), Err(DartError::Alignment));
        assert_eq!(t.map_dma_slab(root, slab + 4), Err(DartError::Alignment));
        assert_eq!((tcr(37), ttbr(37), flush_sid(37)), (0x1094, 0x1494, 0x125));
    }

    #[test]
    fn t8110_ttbr_and_tcr_for_va_bits_select_2_or_3_tables() {
        let pa = 0x100_0300_8000;
        assert_eq!((TCR_TRANSLATE, TCR_THREE_LEVEL, TCR_MASK, ERROR_MASK), (1, 8, 0xf, 0x104));
        for (bits, offset, tcr) in [(1, 2 * PAGE, 1), (36, 2 * PAGE, 1), (37, PAGE, 9), (42, PAGE, 9), (47, PAGE, 9)] {
            assert_eq!(ttbr_for_va_bits(pa, bits), ttbr_value(pa + offset), "{bits}-bit walk");
            assert_eq!(tcr_for_va_bits(bits), Ok(tcr));
            assert_eq!(tcr & TCR_MASK, tcr);
        }
        for bits in [0, 48, 49, 63] {
            assert_eq!(ttbr_for_va_bits(pa, bits), Err(DartError::AddressWidth));
            assert_eq!(tcr_for_va_bits(bits), Err(DartError::AddressWidth));
        }
        assert_eq!(ttbr_for_va_bits(u64::MAX - PAGE + 1, 36), Err(DartError::AddressWidth));
    }

    #[test]
    fn t8110_dart_maps_slab_at_m4_vm_base_1tib() {
        let mut t = DartTables::EMPTY;
        let (tables, slab) = (0x100_0300_0000, 0x100_0302_0000);
        assert_eq!(T8132_USB_VM_BASE, 0x100_0000_4000);
        for (base, bits, root_index, offset, mode) in [
            (T8132_USB_VM_BASE, 42, 16, PAGE, 9),
            (u64::from(DMA_IOVA_BASE), 36, 0, 2 * PAGE, 1),
        ] {
            assert_eq!(t.map_dma_slab_at(tables, slab, base, bits), ttbr_value(tables + offset));
            assert_eq!(tcr_for_va_bits(bits), Ok(mode));
            assert_eq!(u64::from_le(t.root[root_index]), ((tables + 2 * PAGE) >> 4) | 1);
            assert!(t.root.iter().enumerate().all(|(i, &v)| i == root_index || v == 0));
            assert_eq!(u64::from_le(t.middle[0]), ((tables + 3 * PAGE) >> 4) | 1);
            assert!(t.middle[1..].iter().all(|&v| v == 0));
            assert_eq!(t.leaves[0], 0);
            for (page, &entry) in t.leaves[1..5].iter().enumerate() {
                assert_eq!(u64::from_le(entry), (0xfff << 40) | ((slab + page as u64 * PAGE) >> 4) | 1);
            }
            assert!(t.leaves[5..].iter().all(|&v| v == 0));
        }
        assert_eq!(t.map_dma_slab_at(tables, slab, 0, 42), Err(DartError::Alignment));
        for (base, bits) in [(T8132_USB_VM_BASE, 36), (T8132_USB_VM_BASE, 48),
                             (0x100_01ff_c000, 42), (u64::MAX - PAGE + 1, 42)] {
            assert_eq!(t.map_dma_slab_at(tables, slab, base, bits), Err(DartError::AddressWidth));
        }
    }

    #[test]
    fn t8110_dart_maps_slab_at_nonzero_iova_0x4000() {
        let mut t = DartTables::EMPTY;
        let (root, slab) = (0x100_0300_8000, 0x100_0302_0000);
        t.leaves.fill(u64::MAX);
        t.map_dma_slab(root, slab).unwrap();
        assert_eq!((DMA_IOVA_BASE, EVENT_RING_IOVA, TRB_RING_IOVA, BOUNCE_IOVA), (0x4000, 0x4000, 0x5000, 0x6000));
        // IOVA bits [24:14] index the leaf table: the slab's four pages are leaves 1..5.
        assert_eq!(t.leaves[0], 0, "IOVA page 0 unmapped: a NULL DMA address faults");
        for page in 0..4u64 {
            let iova = u64::from(DMA_IOVA_BASE) + page * PAGE;
            let leaf = u64::from_le(t.leaves[(iova >> 14) as usize]);
            assert_eq!(((leaf & ((1 << 38) - 1) & !0x3ff) << 4, leaf >> 40, leaf & 0x3ff), (slab + page * PAGE, 0xfff, 1), "IOVA {iova:#x}");
        }
        assert!(t.leaves[5..].iter().all(|&x| x == 0), "nothing past the slab");
        assert_eq!(u64::from(DMA_IOVA_BASE) + DMA_SLAB_BYTES as u64, 0x14000, "slab IOVAs 0x4000..0x14000");
    }

    #[test]
    fn iova_allocator_skips_reserved_firmware_spans_and_inserts_guard_pages() {
        let mut a = IovaAllocator::new(0x100_0000_0000, 0x300_0000_0000);
        a.reserve(0x100_0000_0000, 0x14_8000).unwrap(); // AVE __TEXT
        a.reserve(0x100_0014_8000, 0x12_c000).unwrap(); // AVE __DATA
        let b0 = a.alloc(0x4000).unwrap();
        assert_eq!(b0, 0x100_0027_4000);
        let b1 = a.alloc(0x8000).unwrap();
        assert_eq!(b1, 0x100_0027_c000, "16 KiB guard page between allocations");
        assert_eq!(a.alloc(0), Err(DartError::Alignment));
    }
}
