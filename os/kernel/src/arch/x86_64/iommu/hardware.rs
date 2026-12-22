// SPDX-License-Identifier: MIT OR Apache-2.0
//! x86 host backing for the assignment protocol. Register mappings belong
//! to the kernel epoch, table pages and the exclusive claim to one domain.
#![deny(unsafe_op_in_unsafe_fn)]

use super::{dmar, firmware::{self, Refusal}, translation_off, Candidate, Page, Platform, Translation};
use crate::{arch::x86_64::{self, apic, time, KLock}, dev::pci, mm};
use alloc::vec::Vec;
use core::{cell::Cell, sync::atomic::{AtomicBool, Ordering}};
use makepad_os_core::{
    abi::{BootInfo, PhysMemKind, PhysMemRegion, PhysSpan, BOOT_FLAG_KVM},
    acpi, drv::{Mmio, PhysMmio}, hal::{HalError, PageFlags, PhysAddr}, pci::PciDeviceDesc,
};

static DMA_USABLE: AtomicBool = AtomicBool::new(false);

struct Window {
    base: u64,
    regs: PhysMmio,
    claimed: AtomicBool,
}

#[derive(Clone, Copy)]
struct Inventory {
    table: &'static [u8],
    windows: &'static [Window],
    reserved: &'static [PhysSpan],
}

static INVENTORY: KLock<Option<Inventory>> = KLock::new(None);

// The loader sorts the map and merges adjacent regions of one kind.
fn covered(map: &[PhysMemRegion], start: u64, end: u64, kind: PhysMemKind) -> bool {
    let n = map.partition_point(|r| r.base <= start);
    n > 0 && map[n - 1].kind == kind as u32 && end <= map[n - 1].base.saturating_add(map[n - 1].len)
}

fn registers(bi: &BootInfo, base: u64, bytes: usize) -> Result<PhysMmio, HalError> {
    let end = base.checked_add(bytes as u64).ok_or(HalError::InvalidArg)?;
    if base == 0 || base % mm::PAGE_SIZE != 0 || end > 1 << x86_64::phys_addr_bits().min(52) {
        return Err(HalError::InvalidArg);
    }
    let map = mm::memory_map(bi);
    // Some firmware leaves device ranges out of its memory map. Retain the
    // boot status check, but assignment needs a positive MMIO declaration.
    let bytes = if covered(map, base, end, PhysMemKind::Mmio) { bytes } else {
        if map.iter().any(|r| r.kind != PhysMemKind::Mmio as u32 && r.kind != PhysMemKind::Reserved as u32
            && r.base < base + mm::PAGE_SIZE && r.base.saturating_add(r.len) > base) {
            return Err(HalError::InvalidArg);
        }
        mm::PAGE_SIZE as usize
    };
    let va = mm::vmm::map_mmio(base, bytes, PageFlags::CACHE_UC)?;
    // SAFETY: this is a permanent UC mapping of an ACPI register window.
    // Boot serializes access, followed by one claim at a time per unit.
    Ok(unsafe { PhysMmio::new_wide64(va as usize, bytes) })
}

// find_sdt stops at the first matching signature. The complementary absent
// signature walks the entire root. Count remapper headers on that complete
// pass to exclude duplicate or mixed descriptions before using either.
fn table(bi: &BootInfo, sig: &[u8; 4]) -> Result<(Option<&'static [u8]>, usize), HalError> {
    let read = x86_64::acpi_reader();
    let missed = Cell::new(false);
    let count = Cell::new(0);
    let result = acpi::find_sdt(bi.acpi_rsdp_phys, &|phys, len| {
        let bytes = read(phys, len);
        match bytes {
            None => missed.set(true),
            Some(b) if len == acpi::SDT_HEADER_LEN => match &b[..4] {
                b"DMAR" | b"IVRS" => count.set(count.get() + 1),
                b"RSDT" | b"XSDT" => {
                    let stride = if b[0] == b'X' { 8 } else { 4 };
                    let size = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
                    if size < len || (size - len) % stride != 0 { missed.set(true); }
                }
                _ => {}
            }
            _ => {}
        }
        bytes
    }, sig);
    if missed.get() { return Err(HalError::Corrupt); }
    match result {
        Ok(t) => Ok((Some(t), count.get())),
        Err(HalError::NotMapped) => Ok((None, count.get())),
        Err(e) => Err(e),
    }
}

fn reserved(bi: &BootInfo) -> Result<Vec<PhysSpan>, HalError> {
    let root = bi.acpi_rsdp_phys;
    let read = x86_64::acpi_reader();
    // SAFETY: the boot reader bounds every firmware table in the immutable
    // direct map. Only physical extents survive this call.
    unsafe {
        let mcfg = acpi::parse_mcfg_from_rsdp(root, read)?;
        let madt = acpi::parse_madt_from_rsdp(root, read)?;
        let hpet = match acpi::parse_hpet_from_rsdp(root, read) {
            Ok(hpet) => Some(hpet),
            Err(HalError::NotMapped) => None,
            Err(e) => return Err(e),
        };
        firmware::reserved(bi, &mcfg, &madt, hpet)
    }
}

fn discover(bi: &BootInfo) -> Result<(), HalError> {
    if bi.acpi_rsdp_phys == 0 {
        return if bi.boot_flags & BOOT_FLAG_KVM != 0 { Ok(()) } else { Err(HalError::NotMapped) };
    }
    let mut windows = Vec::new();
    let mut eligible = true;
    let table = match (table(bi, b"DMAR")?, table(bi, b"IVRS")?) {
        ((None, 0), (None, 0)) => return Ok(()),
        ((Some(table), _), (None, 1)) => {
            if !dmar::identity_dma(table, |base, reg| {
                let regs = registers(bi, base, 4096).ok()?;
                windows.try_reserve(1).ok()?;
                windows.push(Window { base, regs, claimed: AtomicBool::new(false) });
                Some(regs.r32(reg))
            }) { return Err(HalError::Io); }
            table
        }
        ((None, 1), (Some(table), _)) => {
            // SAFETY: the boot reader bounds every firmware table in the
            // immutable direct map and the parse retains only physical bases.
            let ivrs = unsafe { acpi::parse_ivrs_from_rsdp(bi.acpi_rsdp_phys, x86_64::acpi_reader()) }?;
            if ivrs.truncated || ivrs.count == 0 { return Err(HalError::Corrupt); }
            windows.try_reserve(ivrs.count).map_err(|_| HalError::OutOfMemory)?;
            for &base in &ivrs.bases[..ivrs.count] {
                let regs = registers(bi, base, 0x4000)?;
                match translation_off(&regs) {
                    Translation::WasOff => {}
                    Translation::SwitchedOff => {
                        kprintln!("[iommu] firmware translation switched off, assignment unavailable");
                        eligible = false;
                    }
                    Translation::StaysOn => return Err(HalError::Io),
                }
                windows.push(Window { base, regs, claimed: AtomicBool::new(false) });
            }
            table
        }
        _ => return Err(HalError::Corrupt),
    };
    if eligible {
        // Keep exactly one snapshot and one mapping per unit across VM runs.
        let mut copy = Vec::new();
        let Ok(reserved) = reserved(bi) else { return Ok(()) };
        if copy.try_reserve_exact(table.len()).is_err() { return Ok(()); }
        copy.extend_from_slice(table);
        *INVENTORY.lock() = Some(Inventory {
            table: copy.leak(), windows: windows.leak(), reserved: reserved.leak(),
        });
    }
    Ok(())
}

pub(crate) fn init(bi: &BootInfo) {
    match discover(bi) {
        Ok(()) => DMA_USABLE.store(true, Ordering::Release),
        Err(e) => kprintln!("[iommu] identity DMA unverified, drivers disabled: {:?}", e),
    }
}

/// Host-owned devices retain their identity DMA contract during assignment.
pub(crate) fn dma_usable() -> bool { DMA_USABLE.load(Ordering::Acquire) }

fn refuse(reason: Refusal) -> HalError {
    kprintln!("[iommu] assignment unavailable: {:?}", reason);
    match reason {
        Refusal::Unknown(_) => HalError::Unsupported,
        Refusal::Malformed => HalError::Corrupt,
    }
}

pub(super) fn candidate(device: &PciDeviceDesc, path: &[PciDeviceDesc]) -> Result<Candidate, HalError> {
    let inventory = (*INVENTORY.lock()).ok_or_else(|| refuse(Refusal::Unknown("no idle remapper inventory")))?;
    let unit = firmware::find(inventory.table, device, path, x86_64::phys_addr_bits(), apic::is_x2apic(),
        |_| Err(Refusal::Unknown("unverified IVHD entry origin, unit revision and exclusion policy")))
        .map_err(refuse)?;
    let window = inventory.windows.iter().find(|w| w.base == unit.base).ok_or(HalError::NotFound)?;
    let length = match unit.kind {
        firmware::Kind::Intel { .. } => 4096,
        firmware::Kind::Amd { .. } => 0x4000,
    };
    let end = unit.base + length;
    let map = mm::memory_map(crate::boot_info());
    if window.regs.len() != length as usize || !covered(map, unit.base, end, PhysMemKind::Mmio)
        || !firmware::disjoint(inventory.reserved, unit.base, end)
        || inventory.windows.iter().any(|w| !core::ptr::eq(w, window) && w.base < end
            && w.base + w.regs.len() as u64 > unit.base) {
        return Err(refuse(Refusal::Unknown("unverified remapper MMIO aperture")));
    }
    if !firmware::bars_clear(device, |start, limit| firmware::disjoint(inventory.reserved, start, limit)
        && inventory.windows.iter().all(|w| w.base >= limit || w.base + w.regs.len() as u64 <= start)) {
        return Err(refuse(Refusal::Unknown("assigned BAR overlaps protected registers")));
    }
    for i in 0..pci::count() {
        if !firmware::bars_clear(&pci::info(i)?, |start, limit| start >= end || limit <= unit.base) {
            return Err(refuse(Refusal::Unknown("PCI BAR overlaps remapper")));
        }
    }
    window.claimed.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| HalError::AlreadyMapped)?;
    Candidate::new(Physical { window, map }, unit, device).map_err(refuse)
}

pub(crate) struct Physical {
    window: &'static Window,
    map: &'static [PhysMemRegion],
}

impl Drop for Physical {
    fn drop(&mut self) { self.window.claimed.store(false, Ordering::Release); }
}

impl Platform for Physical {
    type Block = Frames;
    type Registers = PhysMmio;
    fn regs(&self) -> &PhysMmio { &self.window.regs }

    fn alloc(&self, order: usize, limit: u64) -> Result<Frames, HalError> {
        let pa = mm::alloc_order_below(order, limit).ok_or(HalError::OutOfMemory)?;
        // SAFETY: the allocator just transferred an exclusively owned,
        // contiguous direct-mapped WB block. It is not yet device-visible.
        unsafe { core::ptr::write_bytes(mm::phys_to_virt(pa.0), 0, (mm::PAGE_SIZE as usize) << order) };
        Ok(Frames { pa, order })
    }

    fn is_ram(&self, start: u64, end: u64) -> bool {
        end <= mm::hhdm_limit() && covered(self.map, start, end, PhysMemKind::Usable)
    }

    fn now_ns(&self) -> u64 { time::monotonic_ns() }
    fn spin(&self) {
        mm::vmm::service_shootdown_if_pending();
        core::hint::spin_loop();
    }
}

pub(crate) struct Frames {
    pa: PhysAddr,
    order: usize,
}

impl Frames {
    fn word(&self, offset: usize) -> *mut u64 {
        assert!(offset % 8 == 0 && offset < (mm::PAGE_SIZE as usize) << self.order);
        mm::phys_to_virt(self.pa.0 + offset as u64).cast()
    }
}

impl Page for Frames {
    fn pa(&self) -> u64 { self.pa.0 }
    fn read(&self, offset: usize) -> u64 {
        // SAFETY: word() bounds an aligned word in this live coherent block.
        unsafe { self.word(offset).read_volatile() }
    }
    fn write(&self, offset: usize, value: u64) {
        // SAFETY: as for read, with a single software writer per unit.
        unsafe { self.word(offset).write_volatile(value) }
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        if let Err(e) = mm::free_order(self.pa, self.order) {
            kprintln!("[iommu] failed to release table backing: {:?}", e);
        }
    }
}
