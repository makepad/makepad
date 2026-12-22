// SPDX-License-Identifier: MIT OR Apache-2.0
//! Fixed PCI guest apertures shared by the x86 kernel and virtual root complex.
//! Register pages containing the physical MSI-X table or PBA are never mapped.
#![forbid(unsafe_code)]

use super::*;
use crate::hal::HalError;
use core::ops::Range;

pub const LOW_WINDOW: Range<u64> = 0xc000_0000..0xd000_0000;
pub const MSIX_CAP: u8 = 0x40;
const PAGE: u64 = 4096;

/// Only profiles with a known direct MMIO surface and a complete device
/// state reset may cross VM boundaries. The monitor model has no VRAM,
/// firmware or persistent state. Its FLR clears every guest-written word.
/// See docs/hw-specs/x86-pci-assignment.md for physical qualification.
pub fn qualified_handoff(boot_flags: u32, port: &PciDeviceDesc, d: &PciDeviceDesc, subsystem: u32) -> bool {
    if boot_flags & crate::abi::BOOT_FLAG_KVM == 0 || subsystem != 0x4d50_4144
        || port.addr != PciAddr::new(0, 0, 5, 0)
        || (port.vendor_id, port.device_id, port.class, port.subclass, port.rev_id) != (0x1b36, 0x4d42, 6, 4, 1) {
        return false;
    }
    let mut bars = [PciBar::default(); PCI_MAX_BARS];
    bars[0] = PciBar { phys: 0xc810_0000, size: 0x4000, ..Default::default() };
    *d == PciDeviceDesc {
        addr: PciAddr::new(0, 1, 0, 0), vendor_id: 0x1b36, device_id: 0x4d47,
        class: PCI_CLASS_DISPLAY, subclass: 2, rev_id: 1, bars,
        msix_cap: 0x40, msix_table_size: 2, msix_table_offset: 0x2000, msix_pba_offset: 0x3000,
        ..Default::default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    pub bar: usize,
    pub bytes: Range<u64>,
}

impl Region {
    fn new(desc: &PciDeviceDesc, bir: u8, offset: u32, length: u64) -> Result<Self, HalError> {
        let bar = usize::from(bir);
        let b = desc.bars.get(bar).ok_or(HalError::InvalidArg)?;
        let start = u64::from(offset);
        let end = start.checked_add(length).ok_or(HalError::InvalidArg)?;
        if start % 8 != 0 || end > b.size || b.flags & PCI_BAR_IO != 0 { return Err(HalError::InvalidArg); }
        Ok(Self { bar, bytes: start..end })
    }

    pub fn pages(&self) -> Range<u64> {
        self.bytes.start & !(PAGE - 1)..self.bytes.end.next_multiple_of(PAGE)
    }
}

/// Validate the complete physical footprints, even when fewer vectors are
/// routed. Table and PBA may share a page, but never a byte.
pub fn msix_regions(d: &PciDeviceDesc) -> Result<[Region; 2], HalError> {
    let n = u64::from(d.msix_table_size);
    if d.msix_cap == 0 || !(1..=2048).contains(&n) { return Err(HalError::Unsupported); }
    let table = Region::new(d, d.msix_table_bir, d.msix_table_offset, n * 16)?;
    let pba = Region::new(d, d.msix_pba_bir, d.msix_pba_offset, n.div_ceil(64) * 8)?;
    if table.bar == pba.bar && table.bytes.start < pba.bytes.end && pba.bytes.start < table.bytes.end {
        return Err(HalError::InvalidArg);
    }
    Ok([table, pba])
}

/// The assigned GPU is the guest's sole PCI endpoint. Pack descending
/// power-of-two BARs without gaps from alignment between successively
/// smaller windows. I/O ports, host capability chains and legacy IRQs
/// never reach the VM. The caller must enforce complete physical isolation.
pub fn layout(d: &PciDeviceDesc, high: Range<u64>) -> Result<PciDeviceDesc, HalError> {
    if d.class != PCI_CLASS_DISPLAY || matches!(d.vendor_id, 0 | 0xffff)
        || high.start < (1 << 32) || high.start >= high.end {
        return Err(HalError::InvalidArg);
    }
    msix_regions(d)?;
    let mut guest = PciDeviceDesc {
        addr: PciAddr { dev: 1, ..Default::default() }, msix_cap: MSIX_CAP,
        irq_line: 0, irq_pin: 0, msi_cap: 0, rebar_cap: 0,
        bars: [PciBar::default(); PCI_MAX_BARS], ..*d
    };
    let mut order: [usize; PCI_MAX_BARS] = core::array::from_fn(|i| i);
    order.sort_unstable_by_key(|&i| (core::cmp::Reverse(d.bars[i].size), i));
    let mut low = LOW_WINDOW;
    let mut high = high;
    for i in order {
        let bar = d.bars[i];
        if bar.size == 0 || bar.flags & PCI_BAR_IO != 0 { continue; }
        let wide = bar.flags & PCI_BAR_64BIT != 0;
        if bar.phys == 0 || bar.size < PAGE || !bar.size.is_power_of_two() || bar.phys % bar.size != 0
            || bar.flags & !(PCI_BAR_64BIT | PCI_BAR_PREFETCH) != 0
            || (wide && d.bars.get(i + 1).is_none_or(|b| b.size != 0)) {
            return Err(HalError::InvalidArg);
        }
        let end = bar.phys.checked_add(bar.size).ok_or(HalError::InvalidArg)?;
        if !wide && end > 1 << 32 { return Err(HalError::InvalidArg); }
        for b in &d.bars[..i] {
            if b.size != 0 && b.flags & PCI_BAR_IO == 0 && b.phys < end
                && bar.phys < b.phys.checked_add(b.size).ok_or(HalError::InvalidArg)? {
                return Err(HalError::InvalidArg);
            }
        }
        let window = if wide { &mut high } else { &mut low };
        let base = window.start.checked_next_multiple_of(bar.size).ok_or(HalError::NoSpace)?;
        window.start = base.checked_add(bar.size).filter(|&v| v <= window.end).ok_or(HalError::NoSpace)?;
        guest.bars[i] = PciBar { phys: base, ..bar };
    }
    Ok(guest)
}

/// Report only the offsets that may be directly mapped. Holes cover the
/// full physical table and PBA pages, including unused vectors and padding.
pub fn direct_ranges(d: &PciDeviceDesc, mut emit: impl FnMut(usize, Range<u64>) -> Result<(), HalError>)
    -> Result<(), HalError> {
    let mut holes = msix_regions(d)?;
    holes.sort_unstable_by_key(|h| h.bytes.start);
    for (i, bar) in d.bars.iter().enumerate() {
        if bar.size == 0 || bar.flags & PCI_BAR_IO != 0 { continue; }
        if !bar.size.is_multiple_of(PAGE) { return Err(HalError::InvalidArg); }
        let mut start = 0;
        for hole in holes.iter().filter(|h| h.bar == i) {
            let pages = hole.pages();
            if start < pages.start { emit(i, start..pages.start)?; }
            start = start.max(pages.end);
        }
        if start < bar.size { emit(i, start..bar.size)?; }
    }
    Ok(())
}

/// Account for every standard capability and each DWORD the owner may
/// touch. A first-match lookup alone cannot exclude an overlapping control,
/// a loop after MSI-X or a second message-signalling capability.
fn standard_caps(cfg: &impl ConfigAccess) -> Result<u16, HalError> {
    if cfg.read16(0x06) & (1 << 4) == 0 { return Err(HalError::Unsupported); }
    let mut at = u16::from(cfg.read8(PCI_CAP_PTR));
    let mut used = 0u64;
    let mut seen = 0u32;
    let mut express = None;
    while at != 0 {
        if at < 0x40 || at & 3 != 0 { return Err(HalError::Corrupt); }
        let header = cfg.read32(at);
        let id = header as u8;
        let words = match id {
            PCI_CAP_ID_PM => 2,
            PCI_CAP_ID_MSI => {
                let ctrl = (header >> 16) as u16;
                3 + u16::from(ctrl & MSI_CTRL_64BIT != 0) + 2 * u16::from(ctrl & (1 << 8) != 0)
            }
            PCI_CAP_ID_MSIX => 3,
            PCI_CAP_ID_EXP => { express = Some(at); 5 }
            _ => return Err(HalError::Unsupported),
        };
        if at + 4 * words > PCI_EXT_CAP_BASE || seen & (1 << id) != 0 {
            return Err(HalError::Corrupt);
        }
        let mask = ((1u64 << words) - 1) << (at / 4);
        if used & mask != 0 { return Err(HalError::Corrupt); }
        used |= mask;
        seen |= 1 << id;
        at = (header >> 8) as u8 as u16;
    }
    express.ok_or(HalError::Unsupported)
}

/// Only ordinary single-function PCIe endpoints with a bounded, well-formed
/// extended list. Reject ARI, ATS, SR-IOV, PRI and PASID even if disabled.
/// The guest never owns config space, including the upstream port's ACS.
pub fn check_endpoint(cfg: &impl ConfigAccess, d: &PciDeviceDesc) -> Result<(), HalError> {
    let cap = standard_caps(cfg)?;
    if d.class != PCI_CLASS_DISPLAY || d.addr.func != 0 || cfg.read8(PCI_HEADER_TYPE) != 0
        || cfg.read32(PCI_VENDOR_ID) != u32::from(d.vendor_id) | (u32::from(d.device_id) << 16)
        || cfg.read16(cap + 2) & 0xf0 != 0
        || cfg.read32(cap + 4) & (3 << 3) != 0 || cfg.read16(cap + 8) & (1 << 9) != 0
        || cfg.read16(PCI_COMMAND) & PCI_CMD_BUS_MASTER != 0 || cfg.read32(0x30) & 1 != 0 {
        return Err(HalError::Unsupported);
    }
    let mut at = PCI_EXT_CAP_BASE;
    loop {
        let header = cfg.read32(at);
        if header == 0 && at == PCI_EXT_CAP_BASE { break; }
        if matches!(header as u16, 0 | 0xffff | 0x0e | 0x0f | 0x10 | 0x13 | 0x1b) {
            return Err(HalError::Unsupported);
        }
        let next = (header >> 20) as u16;
        if next == 0 { break; }
        if next <= at || next & 3 != 0 { return Err(HalError::Corrupt); }
        at = next;
    }
    let m = u16::from(d.msix_cap);
    if !(0x40..=0xf4).contains(&m) || find_cap(cfg, PCI_CAP_ID_MSIX) != d.msix_cap
        || find_cap(cfg, PCI_CAP_ID_MSI) != d.msi_cap
        || (cfg.read16(m + 2) & 0x7ff) + 1 != d.msix_table_size
        || cfg.read32(m + 4) != d.msix_table_offset | u32::from(d.msix_table_bir)
        || cfg.read32(m + 8) != d.msix_pba_offset | u32::from(d.msix_pba_bir) {
        return Err(HalError::Corrupt);
    }
    for (i, bar) in d.bars.iter().enumerate() {
        if bar.size == 0 || bar.flags & PCI_BAR_IO != 0 { continue; }
        let at = PCI_BAR0 + 4 * i as u16;
        let low = cfg.read32(at);
        let mut addr = u64::from(low & !15);
        let wide = bar.flags & PCI_BAR_64BIT != 0;
        if wide { addr |= u64::from(cfg.read32(at + 4)) << 32; }
        if addr != bar.phys || low & 7 != (u32::from(wide) << 2) {
            return Err(HalError::Corrupt);
        }
    }
    Ok(())
}

/// Require a forwarding root port with one downstream bus, positive
/// source and redirect controls, and no direct translated peer path.
pub fn check_root(cfg: &impl ConfigAccess, endpoint: &PciDeviceDesc) -> Result<(), HalError> {
    let port = read_bridge(cfg).ok_or(HalError::Unsupported)?;
    let cap = standard_caps(cfg)?;
    let acs = read_acs(cfg).ok_or(HalError::Unsupported)?;
    let mut checked = *endpoint;
    let forwarding = PCI_CMD_BUS_MASTER | PCI_CMD_MEM_SPACE;
    if cfg.read16(cap + 2) & 0xf0 != 0x40
        || cfg.read16(PCI_COMMAND) & forwarding != forwarding
        || port.secondary == 0 || port.secondary != port.subordinate || port.secondary != endpoint.addr.bus
        || acs.capability & acs.control & 15 != 15 || acs.control & (1 << 6) != 0
        || mark_unassigned_bars(&mut checked, Some(&port)) != 0 {
        return Err(HalError::Unsupported);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn card() -> PciDeviceDesc {
        let mut d = PciDeviceDesc {
            addr: PciAddr::new(0, 7, 0, 0), vendor_id: 0x1234, device_id: 0x5678,
            class: PCI_CLASS_DISPLAY, msi_cap: 0x50, msix_cap: 0x60, msix_table_size: 1024,
            msix_table_offset: 0x1800, msix_pba_offset: 0x6800,
            ..Default::default()
        };
        d.bars[0] = PciBar { phys: 0x8400_0000, size: 1 << 20, ..Default::default() };
        d.bars[1] = PciBar { phys: 16 << 30, size: 1 << 28, flags: PCI_BAR_64BIT, ..Default::default() };
        d.bars[3] = PciBar { phys: 32 << 30, size: 16 << 30, flags: PCI_BAR_64BIT | PCI_BAR_PREFETCH, ..Default::default() };
        d.bars[5] = PciBar { phys: 0x80, size: 0x20, flags: PCI_BAR_IO, ..Default::default() };
        d
    }

    #[test]
    fn exclusive_pci_layout_is_disjoint_and_omits_host_ports_and_routes() {
        let d = card();
        let high = 8 << 30..64 << 30;
        let g = layout(&d, high.clone()).unwrap();
        assert_eq!(g.addr, PciAddr::new(0, 0, 1, 0));
        assert_eq!((g.msi_cap, g.msix_cap), (0, MSIX_CAP));
        assert_eq!(g.bars[0].phys, LOW_WINDOW.start);
        assert_eq!(g.bars[3].phys, 16 << 30);
        assert_eq!(g.bars[1].phys, 32 << 30);
        assert_eq!(g.bars[5], PciBar::default());
        assert_eq!(layout(&g, high).unwrap(), g);
        assert_eq!(layout(&d, 8 << 30..32 << 30), Err(HalError::NoSpace));
        let mut bad = d;
        bad.bars[1].phys = d.bars[3].phys;
        assert_eq!(layout(&bad, 8 << 30..64 << 30), Err(HalError::InvalidArg));
        bad = d;
        bad.bars[4] = d.bars[0];
        assert!(layout(&bad, 8 << 30..64 << 30).is_err());
    }

    #[test]
    fn all_hardware_vector_pages_are_trapped_even_when_only_a_prefix_is_advertised() {
        let mut d = card();
        let mut ranges = Vec::new();
        direct_ranges(&d, |i, r| { ranges.push((i, r)); Ok(()) }).unwrap();
        assert_eq!(ranges, [
            (0, 0..0x1000), (0, 0x7000..1 << 20),
            (1, 0..1 << 28), (3, 0..16 << 30),
        ]);
        d.msix_pba_offset = 0x5800;
        ranges.clear();
        direct_ranges(&d, |i, r| { ranges.push((i, r)); Ok(()) }).unwrap();
        assert_eq!(ranges[1], (0, 0x6000..1 << 20));
        d.msix_pba_offset -= 8;
        assert!(msix_regions(&d).is_err());
        d.msix_pba_offset = u32::MAX - 7;
        assert!(msix_regions(&d).is_err());
        d.msix_pba_bir = 5;
        d.msix_pba_offset = 0;
        assert!(msix_regions(&d).is_err());
        d.msix_pba_bir = 6;
        assert!(msix_regions(&d).is_err());
    }
}
