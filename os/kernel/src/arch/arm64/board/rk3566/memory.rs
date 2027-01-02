//! Physical memory of the 1 GB boards, rk3566.rk3566-soc-io-map "Memory map".
#![forbid(unsafe_code)]

use makepad_os_core::{arm64::PAGE_SIZE, dtb::{DtbMemRegion as Region, DtbRegionList, DtbView}, hal::HalError};

/// The peripherals. Neither the PCIe windows below nor the BootROM above are mapped.
pub const APERTURE: Region = Region { base: 0xfc00_0000, size: 0x028e_0000 };
/// No DRAM bank reaches the PCIe windows, the lowest device addresses.
pub const DRAM_LIMIT: u64 = 0xf000_0000;

/// What the loader placed in DRAM besides the reservations its tree names.
#[derive(Clone, Copy, Debug, Default)]
pub struct Loaded {
    pub kernel: Region,
    pub dtb: Region,
    /// Empty without one.
    pub initrd: Region,
    /// What firmware holds on this board though the tree does not reserve it. Empty without such.
    /// It need not be in a bank.
    pub firmware: Region,
}

/// DRAM as the kernel uses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub banks: DtbRegionList,
    pub reserved: DtbRegionList,
    /// Whole pages nobody holds.
    pub free: DtbRegionList,
}

fn end(r: Region) -> Option<u64> { r.base.checked_add(r.size) }

fn overlaps(a: Region, b: Region) -> bool {
    a.size != 0 && b.size != 0 && a.base < b.base.saturating_add(b.size) && b.base < a.base.saturating_add(a.size)
}

/// The pages wholly inside `span`.
fn pages(span: Region) -> Option<Region> {
    let base = span.base.checked_next_multiple_of(PAGE_SIZE)?;
    let end = end(span)? & !(PAGE_SIZE - 1);
    (base < end).then(|| Region { base, size: end - base })
}

/// The banks of the live tree without `/memreserve/`, `/reserved-memory` and what the loader
/// placed. Firmware's own share is only known from the tree, so a tree that cannot be taken
/// whole, or that contradicts itself, is refused.
pub fn plan(dtb: &DtbView, loaded: &Loaded) -> Result<Plan, HalError> {
    let (banks, mut reserved) = (dtb.memory_regions(), dtb.reserved_regions());
    reserved.push(loaded.firmware);
    if banks.is_empty() || banks.dropped != 0 || reserved.dropped != 0 { return Err(HalError::InvalidArg); }
    for (i, &bank) in banks.as_slice().iter().enumerate() {
        if end(bank).is_none_or(|e| e > DRAM_LIMIT) || banks.as_slice()[..i].iter().any(|&b| overlaps(b, bank)) {
            return Err(HalError::InvalidArg);
        }
    }
    if reserved.as_slice().iter().any(|&r| end(r).is_none()) { return Err(HalError::InvalidArg); }
    let held = [loaded.kernel, loaded.dtb, loaded.initrd];
    for (i, &span) in held.iter().enumerate().filter(|(_, r)| r.size != 0) {
        let inside = banks.as_slice().iter().any(|&b| b.base <= span.base && end(span).is_some_and(|e| end(b).is_some_and(|b| e <= b)));
        if !inside || held[..i].iter().any(|&r| overlaps(r, span)) { return Err(HalError::InvalidArg); }
    }
    if held.iter().any(|&r| overlaps(r, loaded.firmware)) { return Err(HalError::InvalidArg); }
    // A loader may list its own tree or initrd as reserved, but nothing may own the kernel's pages.
    if reserved.as_slice().iter().any(|&r| overlaps(r, loaded.kernel)) { return Err(HalError::InvalidArg); }
    let usable = dtb.usable_memory(&[loaded.kernel, loaded.dtb, loaded.initrd, loaded.firmware]);
    if usable.dropped != 0 { return Err(HalError::OutOfMemory); }
    let mut free = DtbRegionList::default();
    for range in usable.as_slice().iter().copied().filter_map(pages) { free.push(range); }
    if free.is_empty() { return Err(HalError::OutOfMemory); }
    Ok(Plan { banks, reserved, free })
}
