//! The UEFI memory map as the loader hands it to the kernel: lane 5D.
//!
//! `translate` turns the firmware's descriptors into the kernel's `PhysMemRegion` list. The
//! loader only fetches the descriptors; everything that decides what the kernel may use is
//! here, where a host test can feed it any map.
#![deny(unsafe_code)]

use crate::abi::{PhysMemKind, PhysMemRegion, VA_DMA_BASE, VA_HHDM_BASE};

/// `EFI_MEMORY_TYPE` values the translation tells apart.
pub const EFI_LOADER_CODE: u32 = 1;
pub const EFI_LOADER_DATA: u32 = 2;
pub const EFI_BOOT_SERVICES_CODE: u32 = 3;
pub const EFI_BOOT_SERVICES_DATA: u32 = 4;
pub const EFI_CONVENTIONAL: u32 = 7;
pub const EFI_ACPI_RECLAIM: u32 = 9;
pub const EFI_ACPI_NVS: u32 = 10;
pub const EFI_MMIO: u32 = 11;
pub const EFI_MMIO_PORT_SPACE: u32 = 12;

pub const EFI_PAGE: u64 = 4096;

/// The fields of one `EFI_MEMORY_DESCRIPTOR` the translation reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EfiDesc {
    pub memory_type: u32,
    pub physical_start: u64,
    pub number_of_pages: u64,
}

impl EfiDesc {
    /// The first address past the region; a descriptor that would wrap ends at the top.
    pub fn end(&self) -> u64 {
        self.physical_start.saturating_add(self.number_of_pages.saturating_mul(EFI_PAGE))
    }
}

/// Memory of this type is RAM: the direct map must reach its end.
pub fn is_ram(memory_type: u32) -> bool {
    matches!(
        memory_type,
        EFI_LOADER_CODE | EFI_LOADER_DATA | EFI_BOOT_SERVICES_CODE | EFI_BOOT_SERVICES_DATA | EFI_CONVENTIONAL | EFI_ACPI_RECLAIM | EFI_ACPI_NVS
    )
}

/// The kind a firmware region has for the kernel. The map is the one `ExitBootServices`
/// accepted, so boot-services memory is free RAM by the time the kernel reads it (the
/// firmware's page tables and the stack the loader runs on live there, and both are left
/// behind at the jump). The loader's own image and data stay set apart: the loader is still
/// running from them when the kernel's tables come on.
pub fn kind_of(memory_type: u32) -> PhysMemKind {
    match memory_type {
        EFI_CONVENTIONAL | EFI_BOOT_SERVICES_CODE | EFI_BOOT_SERVICES_DATA => PhysMemKind::Usable,
        EFI_LOADER_CODE | EFI_LOADER_DATA => PhysMemKind::BootloaderReclaimable,
        EFI_ACPI_RECLAIM => PhysMemKind::AcpiReclaimable,
        EFI_ACPI_NVS => PhysMemKind::AcpiNvs,
        EFI_MMIO | EFI_MMIO_PORT_SPACE => PhysMemKind::Mmio,
        _ => PhysMemKind::Reserved,
    }
}

/// Where the direct map of physical memory ends: at the end of RAM, never below 4 GiB (device
/// registers and firmware tables live there), and never beyond what the CPU can address
/// (`phys_addr_bits`, CPUID 0x8000_0008) or the direct map's slot of addresses holds. The
/// loader maps up to here and the kernel computes the same end from the same inputs.
pub fn direct_map_end(ram_end: u64, phys_addr_bits: u32) -> u64 {
    const FOUR_GIB: u64 = 4 << 30;
    let addressable = (1u64 << phys_addr_bits.clamp(32, 52)).min(VA_DMA_BASE - VA_HHDM_BASE);
    ram_end.min(addressable).max(FOUR_GIB)
}

/// Is every byte of `[base, end)` RAM the kernel was handed: usable, left by the loader, or
/// boot data? The kernel asks this of the low pages before it writes a trampoline there.
pub fn range_is_kernel_ram(regions: &[PhysMemRegion], base: u64, end: u64) -> bool {
    let ours = |kind: u32| kind == PhysMemKind::Usable as u32 || kind == PhysMemKind::BootloaderReclaimable as u32 || kind == PhysMemKind::BootData as u32;
    let mut at = base;
    while at < end {
        match regions.iter().find(|r| ours(r.kind) && r.base <= at && at < r.base.saturating_add(r.len)) {
            Some(r) => at = r.base.saturating_add(r.len),
            None => return false,
        }
    }
    true
}

/// The kernel's memory map, filled in place.
struct RegionList<'a> {
    regions: &'a mut [PhysMemRegion],
    len: usize,
}

fn droppable(kind: u32) -> bool {
    kind == PhysMemKind::Reserved as u32 || kind == PhysMemKind::Mmio as u32
}

impl RegionList<'_> {
    /// Appends, joining a region that continues the previous one.
    ///
    /// When the array is full it is first sorted and merged, which joins neighbours that
    /// arrived out of order. If it is still full, an entry the kernel never reads gives way
    /// (firmware-reserved or device address space), and only when there is none left does RAM
    /// go unused: the smallest piece, never RAM the kernel must keep off.
    fn push(&mut self, base: u64, len: u64, kind: PhysMemKind) {
        if len == 0 || self.regions.is_empty() {
            return;
        }
        if self.join_last(base, len, kind) {
            return;
        }
        if self.len == self.regions.len() {
            self.sort_and_merge();
            if self.join_any(base, len, kind) {
                return;
            }
        }
        if self.len == self.regions.len() {
            if droppable(kind as u32) {
                return;
            }
            let victim = match (0..self.len).rev().find(|&i| droppable(self.regions[i].kind)) {
                Some(i) => i,
                None => {
                    // Nothing but RAM and boot data left: give up the smallest usable piece,
                    // which may be the new one.
                    let smallest = (0..self.len).filter(|&i| self.regions[i].kind == PhysMemKind::Usable as u32).min_by_key(|&i| self.regions[i].len);
                    match smallest {
                        Some(i) if kind != PhysMemKind::Usable || self.regions[i].len < len => i,
                        _ => return,
                    }
                }
            };
            self.regions.copy_within(victim + 1..self.len, victim);
            self.len -= 1;
        }
        self.regions[self.len] = PhysMemRegion::new(base, len, kind);
        self.len += 1;
    }

    fn join_last(&mut self, base: u64, len: u64, kind: PhysMemKind) -> bool {
        let Some(last) = self.regions[..self.len].last_mut() else { return false };
        if last.kind != kind as u32 || last.base.checked_add(last.len) != Some(base) {
            return false;
        }
        last.len += len;
        true
    }

    /// Joins the region to whichever entry of its kind it continues or precedes. Only a full
    /// list looks this far: no entry gives way while a join would do.
    fn join_any(&mut self, base: u64, len: u64, kind: PhysMemKind) -> bool {
        let Some(end) = base.checked_add(len) else { return false };
        for r in &mut self.regions[..self.len] {
            if r.kind != kind as u32 {
                continue;
            }
            if r.base.checked_add(r.len) == Some(base) {
                r.len += len;
                return true;
            }
            if r.base == end {
                r.base = base;
                r.len += len;
                return true;
            }
        }
        false
    }

    /// Orders by address and joins neighbours of one kind. In place: an insertion sort (the
    /// firmware's map arrives nearly sorted) and one pass.
    fn sort_and_merge(&mut self) {
        for i in 1..self.len {
            let r = self.regions[i];
            let mut j = i;
            while j > 0 && self.regions[j - 1].base > r.base {
                self.regions[j] = self.regions[j - 1];
                j -= 1;
            }
            self.regions[j] = r;
        }
        let count = self.len;
        self.len = 0;
        for i in 0..count {
            let r = self.regions[i];
            if self.len != 0 {
                let last = &mut self.regions[self.len - 1];
                if last.kind == r.kind && last.base.checked_add(last.len) == Some(r.base) {
                    last.len += r.len;
                    continue;
                }
            }
            self.regions[self.len] = r;
            self.len += 1;
        }
    }
}

/// Translates the firmware's map into `out` and returns how many regions it wrote, ordered by
/// address with neighbours of one kind joined.
///
/// `own` are the loader's allocations that get their own kind, as `(base, len, kind)`: what
/// the kernel may reuse (its image, its tables and stack: `Usable`, and kept out of the frame
/// allocator by `BootInfo` while this epoch runs) and the boot data that outlives every kernel
/// (`BootData`). A descriptor an own block lies in is split around it.
///
/// A map with more regions than `out` holds loses entries the kernel never reads first
/// (reserved and device address space), then the smallest pieces of usable RAM; boot data and
/// ACPI memory are never dropped.
///
/// Cost: one pass over the descriptors, each checked against every own block (the loader has
/// seven at most); a full `out` is sorted in place, which is quadratic in `out.len()` only for
/// a map that arrives unordered.
pub fn translate(descs: impl Iterator<Item = EfiDesc>, own: &[(u64, u64, PhysMemKind)], out: &mut [PhysMemRegion]) -> usize {
    let mut list = RegionList { regions: out, len: 0 };
    for d in descs {
        let kind = kind_of(d.memory_type);
        let end = d.end();
        let mut cur = d.physical_start;
        while cur < end {
            // The lowest of the loader's blocks that still overlaps the rest of this entry.
            let next = own.iter().filter(|&&(base, len, _)| len != 0 && base.saturating_add(len) > cur && base < end).min_by_key(|&&(base, _, _)| base);
            match next {
                Some(&(base, len, own_kind)) => {
                    let start = base.max(cur);
                    let stop = base.saturating_add(len).min(end);
                    list.push(cur, start - cur, kind);
                    list.push(start, stop - start, own_kind);
                    cur = stop;
                }
                None => {
                    list.push(cur, end - cur, kind);
                    cur = end;
                }
            }
        }
    }
    list.sort_and_merge();
    list.len
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::MAX_MEM_REGIONS;
    use std::vec::Vec;

    const MIB: u64 = 1 << 20;

    fn desc(memory_type: u32, start: u64, len: u64) -> EfiDesc {
        EfiDesc { memory_type, physical_start: start, number_of_pages: len / EFI_PAGE }
    }

    fn bytes_of(regions: &[PhysMemRegion], kind: PhysMemKind) -> u64 {
        regions.iter().filter(|r| r.kind == kind as u32).map(|r| r.len).sum()
    }

    /// Ordered by address, nothing overlapping, no two neighbours that should have been joined.
    fn assert_canonical(regions: &[PhysMemRegion]) {
        for pair in regions.windows(2) {
            assert!(pair[0].base + pair[0].len <= pair[1].base, "{:#x}+{:#x} overlaps {:#x}", pair[0].base, pair[0].len, pair[1].base);
            assert!(pair[0].kind != pair[1].kind || pair[0].base + pair[0].len != pair[1].base, "two joinable regions at {:#x}", pair[1].base);
        }
        assert!(regions.iter().all(|r| r.len != 0), "an empty region was kept");
    }

    /// 300 descriptors in a scrambled order: 150 pieces of RAM (30 of them a conventional and
    /// a boot-services descriptor side by side), 118 firmware-reserved or device pieces between
    /// them and two ACPI regions, nothing joinable across a gap. That is 270 regions for an
    /// array of 256, so 14 of the ones the kernel never reads give way and every byte of RAM
    /// stays.
    #[test]
    fn uefi_map_translate_300_descriptors_merges_and_never_drops_ram() {
        let mut descs = Vec::new();
        let mut ram_bytes = 0;
        for i in 0..150u64 {
            let at = MIB + i * 4 * MIB;
            if i < 30 {
                // Two descriptors that are one usable region for the kernel.
                descs.push(desc(EFI_CONVENTIONAL, at, MIB / 2));
                descs.push(desc(if i % 2 == 0 { EFI_BOOT_SERVICES_DATA } else { EFI_BOOT_SERVICES_CODE }, at + MIB / 2, MIB / 2 + i * EFI_PAGE));
            } else {
                descs.push(desc(EFI_CONVENTIONAL, at, MIB + i * EFI_PAGE));
            }
            ram_bytes += MIB + i * EFI_PAGE;
            // A hole, then a piece the kernel never reads, then another hole.
            if i < 118 {
                descs.push(desc(if i % 3 == 0 { EFI_MMIO } else { 0 }, at + 2 * MIB, MIB));
            }
        }
        descs.push(desc(EFI_ACPI_RECLAIM, 700 * MIB, MIB));
        descs.push(desc(EFI_ACPI_NVS, 702 * MIB, MIB));
        assert_eq!(descs.len(), 300);
        // Scrambled: 7 is coprime to 300, so every descriptor is visited once.
        let scrambled = (0..300).map(|i| descs[i * 7 % 300]);

        let mut out = [PhysMemRegion::new(0, 0, PhysMemKind::Reserved); MAX_MEM_REGIONS];
        let n = translate(scrambled, &[], &mut out);
        let regions = &out[..n];
        assert_canonical(regions);
        assert_eq!(bytes_of(regions, PhysMemKind::Usable), ram_bytes, "every byte of usable RAM is kept");
        let usable: Vec<&PhysMemRegion> = regions.iter().filter(|r| r.kind == PhysMemKind::Usable as u32).collect();
        assert_eq!(usable.len(), 150, "each pair of RAM descriptors became one region");
        for (i, r) in usable.iter().enumerate() {
            let i = i as u64;
            assert_eq!((r.base, r.len), (MIB + i * 4 * MIB, MIB + i * EFI_PAGE), "usable region {i}");
        }
        assert_eq!(bytes_of(regions, PhysMemKind::AcpiReclaimable), MIB, "ACPI tables are never dropped");
        assert_eq!(bytes_of(regions, PhysMemKind::AcpiNvs), MIB, "nor is the firmware's storage");
        let dropped = 118 - regions.iter().filter(|r| droppable(r.kind)).count();
        assert_eq!((n, dropped), (MAX_MEM_REGIONS, 270 - MAX_MEM_REGIONS), "the array is full, and exactly the overflow gave way");

        // In order and with room to spare, nothing is dropped at all.
        let mut wide = [PhysMemRegion::new(0, 0, PhysMemKind::Reserved); 400];
        let n = translate(descs.iter().copied(), &[], &mut wide);
        assert_eq!(n, 150 + 118 + 2, "every region is kept when the array has room");
        assert_canonical(&wide[..n]);
        assert_eq!(bytes_of(&wide[..n], PhysMemKind::Reserved) + bytes_of(&wide[..n], PhysMemKind::Mmio), 118 * MIB);

        // With nothing but RAM and no room, the smallest pieces go, never a larger one for a
        // smaller, and what is written is still in order.
        let ram_only = (0..40u64).map(|i| desc(EFI_CONVENTIONAL, MIB + i * 4 * MIB, (1 + (i * 13) % 40) * EFI_PAGE));
        let mut small = [PhysMemRegion::new(0, 0, PhysMemKind::Reserved); 8];
        let n = translate(ram_only, &[], &mut small);
        assert_eq!(n, 8);
        assert_canonical(&small[..n]);
        let mut kept: Vec<u64> = small[..n].iter().map(|r| r.len / EFI_PAGE).collect();
        kept.sort_unstable();
        assert_eq!(kept, [33, 34, 35, 36, 37, 38, 39, 40], "the eight largest pieces of 40 are the ones kept");
        assert_eq!(translate(descs.iter().copied(), &[], &mut []), 0, "an empty array takes nothing and does not panic");
    }

    /// The loader's own blocks split the descriptors they lie in, keep their kinds, and join
    /// with a neighbour of the same kind; a block that spans two descriptors is found in both.
    #[test]
    fn uefi_map_own_blocks_split_and_keep_kinds() {
        let descs = [
            desc(EFI_LOADER_DATA, 16 * MIB, 16 * MIB),   // the loader's allocations live here
            desc(EFI_CONVENTIONAL, 32 * MIB, 32 * MIB),  // free RAM right behind them
            desc(EFI_LOADER_CODE, 64 * MIB, MIB),        // the loader's image
            desc(EFI_BOOT_SERVICES_DATA, 0, 640 * 1024), // low memory
            desc(EFI_ACPI_NVS, 100 * MIB, MIB),
        ];
        let own = [
            (18 * MIB, 2 * MIB, PhysMemKind::Usable),   // the kernel image
            (20 * MIB, MIB, PhysMemKind::BootData),     // BootInfo, the map, the crash log
            (31 * MIB, 2 * MIB, PhysMemKind::BootData), // the RAM disk: the end of one descriptor, the start of the next
            (24 * MIB, 0, PhysMemKind::BootData),       // an empty block changes nothing
            (200 * MIB, MIB, PhysMemKind::BootData),    // a block in no descriptor is not invented
        ];
        let mut out = [PhysMemRegion::new(0, 0, PhysMemKind::Reserved); 16];
        let n = translate(descs.iter().copied(), &own, &mut out);
        let got: Vec<(u64, u64, u32)> = out[..n].iter().map(|r| (r.base, r.len, r.kind)).collect();
        let want = [
            (0, 640 * 1024, PhysMemKind::Usable),
            (16 * MIB, 2 * MIB, PhysMemKind::BootloaderReclaimable),
            (18 * MIB, 2 * MIB, PhysMemKind::Usable),
            (20 * MIB, MIB, PhysMemKind::BootData),
            (21 * MIB, 10 * MIB, PhysMemKind::BootloaderReclaimable),
            (31 * MIB, 2 * MIB, PhysMemKind::BootData),
            (33 * MIB, 31 * MIB, PhysMemKind::Usable),
            (64 * MIB, MIB, PhysMemKind::BootloaderReclaimable),
            (100 * MIB, MIB, PhysMemKind::AcpiNvs),
        ];
        assert_eq!(got, want.map(|(b, l, k)| (b, l, k as u32)));
        assert_canonical(&out[..n]);
        let total: u64 = descs.iter().map(|d| d.number_of_pages * EFI_PAGE).sum();
        assert_eq!(out[..n].iter().map(|r| r.len).sum::<u64>(), total, "splitting loses and adds no byte");

        // The kinds the kernel sees, and which of them the direct map must reach.
        for (memory_type, kind, ram) in [
            (EFI_CONVENTIONAL, PhysMemKind::Usable, true),
            (EFI_BOOT_SERVICES_CODE, PhysMemKind::Usable, true),
            (EFI_LOADER_DATA, PhysMemKind::BootloaderReclaimable, true),
            (EFI_ACPI_RECLAIM, PhysMemKind::AcpiReclaimable, true),
            (EFI_ACPI_NVS, PhysMemKind::AcpiNvs, true),
            (EFI_MMIO, PhysMemKind::Mmio, false),
            (EFI_MMIO_PORT_SPACE, PhysMemKind::Mmio, false),
            (0, PhysMemKind::Reserved, false),
            (5, PhysMemKind::Reserved, false),  // runtime services code stays the firmware's
            (6, PhysMemKind::Reserved, false),  // and so does its data
            (8, PhysMemKind::Reserved, false),  // memory with errors
            (14, PhysMemKind::Reserved, false), // persistent memory
        ] {
            assert_eq!((kind_of(memory_type), is_ram(memory_type)), (kind, ram), "memory type {memory_type}");
        }
        // A descriptor that would run past the end of the address space is cut there.
        let top = EfiDesc { memory_type: EFI_CONVENTIONAL, physical_start: u64::MAX - 0xFFF, number_of_pages: u64::MAX };
        assert_eq!(top.end(), u64::MAX);

        // The low pages a trampoline goes to: the kernel's only where every byte is RAM it
        // was handed, across region borders and never through a hole or firmware memory.
        let map = &out[..n];
        assert!(range_is_kernel_ram(map, 0x8000, 0xA000), "inside usable low memory");
        assert!(range_is_kernel_ram(map, 17 * MIB, 22 * MIB), "across reclaimable, usable and boot data");
        assert!(!range_is_kernel_ram(map, 639 * 1024, 641 * 1024), "past the end of low memory");
        assert!(!range_is_kernel_ram(map, 100 * MIB, 100 * MIB + 0x1000), "ACPI memory is not the kernel's to write");
        assert!(!range_is_kernel_ram(&[], 0x8000, 0xA000), "nor is anything on an empty map");

        // The direct map: to the end of RAM, at least 4 GiB, at most what the CPU addresses.
        const GIB: u64 = 1 << 30;
        assert_eq!(direct_map_end(256 * MIB, 48), 4 * GIB, "small machines still map their device registers");
        assert_eq!(direct_map_end(6 * GIB, 48), 6 * GIB);
        assert_eq!(direct_map_end(70 * GIB, 36), 64 * GIB, "a map entry beyond the CPU's address width is not mapped");
        assert_eq!(direct_map_end(u64::MAX, 52), VA_DMA_BASE - VA_HHDM_BASE, "nor one beyond the direct map's slot");
        assert_eq!(direct_map_end(8 * GIB, 0), 4 * GIB, "a CPU that reports no width is taken as 32 bits");
    }
}
