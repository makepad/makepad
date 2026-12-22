// SPDX-License-Identifier: MIT OR Apache-2.0
//! Conservative assignment admission. A table sufficient for identity DMA
//! boot need not describe an isolatable unit. See the topology requirements
//! in docs/hw-specs/x86-pci-assignment.md.
#![forbid(unsafe_code)]

use super::{amd, dmar, tables::{intersects_msi, PAGE}};
use alloc::vec::Vec;
use makepad_os_core::{
    abi::{BootInfo, PhysSpan, VIRTIO_MMIO_SLOT_LEN},
    acpi::{checksum8, HpetInfo, MadtInfo, McfgInfo}, hal::HalError,
    pci::{PciDeviceDesc, PCI_BAR_IO, PCI_CLASS_DISPLAY},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Refusal {
    Malformed,
    Unknown(&'static str),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Kind {
    Intel { extended: bool },
    Amd { guest_bits: u8, off_control: u64 },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Unit {
    pub kind: Kind,
    pub base: u64,
    pub host_bits: u8,
    pub requester: u16,
}

/// Keep the reserved windows from this boot. A programmed BAR or an ACPI
/// remapper base alone does not establish exclusive MMIO ownership.
pub(super) fn reserved(bi: &BootInfo, mcfg: &McfgInfo, madt: &MadtInfo, hpet: Option<HpetInfo>)
    -> Result<Vec<PhysSpan>, HalError> {
    if mcfg.truncated || mcfg.count == 0 || madt.ioapic_count == madt.ioapics.len() {
        return Err(HalError::Unsupported);
    }
    let mut spans = Vec::new();
    spans.try_reserve_exact(3 + mcfg.count + madt.ioapic_count + bi.virtio_mmio.len())
        .map_err(|_| HalError::OutOfMemory)?;
    spans.push(PhysSpan::new(madt.lapic_phys_addr, PAGE));
    if let Some(h) = hpet { spans.push(PhysSpan::new(h.phys_addr, PAGE)); }
    if bi.fb.present != 0 { spans.push(PhysSpan::new(bi.fb.phys_base, bi.fb.size)); }
    for w in &mcfg.entries[..mcfg.count] { spans.push(PhysSpan::new(w.base, w.len())); }
    for a in &madt.ioapics[..madt.ioapic_count] { spans.push(PhysSpan::new(u64::from(a.phys_addr), PAGE)); }
    for v in bi.virtio_mmio.iter().filter(|v| v.phys_base != 0) {
        spans.push(PhysSpan::new(v.phys_base, VIRTIO_MMIO_SLOT_LEN));
    }
    if spans.iter().any(|s| s.base == 0 || s.len == 0 || s.base.checked_add(s.len).is_none()) {
        return Err(HalError::Corrupt);
    }
    Ok(spans)
}

pub(super) fn disjoint(spans: &[PhysSpan], base: u64, end: u64) -> bool {
    !intersects_msi(base, end) && !spans.iter().any(|s| base < s.base + s.len && s.base < end)
}

pub(super) fn bars_clear(d: &PciDeviceDesc, mut check: impl FnMut(u64, u64) -> bool) -> bool {
    d.bars.iter().filter(|b| b.flags & PCI_BAR_IO == 0 && b.size != 0)
        .all(|b| b.phys.checked_add(b.size).is_some_and(|end| check(b.phys, end)))
}

/// Both DMAR and IVRS start their variable-length records at 48 and carry
/// an inclusive little-endian length at offset 2.
pub(crate) fn record<'a>(records: &mut &'a [u8]) -> Result<&'a [u8], Refusal> {
    let [_, _, lo, hi, ..] = **records else { return Err(Refusal::Malformed) };
    let len = usize::from(u16::from_le_bytes([lo, hi]));
    if len < 4 || len > records.len() { return Err(Refusal::Malformed); }
    let (item, tail) = records.split_at(len);
    *records = tail;
    Ok(item)
}

pub(super) fn find<'a>(table: &'a [u8], device: &PciDeviceDesc, path: &[PciDeviceDesc],
    cpu_bits: u32, x2apic: bool,
    layout: impl FnOnce(&'a [u8]) -> Result<amd::Layout<'a>, Refusal>) -> Result<Unit, Refusal> {
    if table.len() < 48 || u32::from_le_bytes(table[4..8].try_into().unwrap()) as usize != table.len()
        || checksum8(table) != 0 || !(32..=52).contains(&cpu_bits) {
        return Err(Refusal::Malformed);
    }
    let addr = device.addr;
    if device.class != PCI_CLASS_DISPLAY || !(1..=2048).contains(&device.msix_table_size)
        || device.msix_cap == 0 || path.iter().any(|d| (d.class, d.subclass) != (6, 4)) {
        return Err(Refusal::Unknown("unverified PCI display endpoint or bridge path"));
    }
    let mut buses = [false; 256];
    for d in path.iter().chain(core::iter::once(device)) {
        if d.addr.segment != addr.segment || d.addr.dev >= 32 || d.addr.func >= 8
            || core::mem::replace(&mut buses[usize::from(d.addr.bus)], true) {
            return Err(Refusal::Malformed);
        }
    }
    let requester = u16::from(addr.bus) << 8 | u16::from(addr.dev) << 3 | u16::from(addr.func);
    let mut host_bits = cpu_bits as u8;
    let (base, kind) = match &table[..4] {
        b"DMAR" => {
            if !(31..=51).contains(&table[36]) { return Err(Refusal::Malformed); }
            host_bits = host_bits.min(table[36] + 1);
            if table[37] & 1 == 0 || x2apic && table[37] & 2 != 0 {
                return Err(Refusal::Unknown("DMAR interrupt remapping or x2APIC opt-out"));
            }
            (dmar::dedicated(&table[48..], path, device)?, Kind::Intel { extended: x2apic })
        }
        b"IVRS" => amd::dedicated(&table[48..], addr.segment, requester, &mut host_bits, layout)?,
        _ => return Err(Refusal::Malformed),
    };
    if base == 0 || base >> host_bits != 0 { return Err(Refusal::Malformed); }
    Ok(Unit { kind, base, requester, host_bits })
}
