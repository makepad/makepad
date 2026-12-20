// SPDX-License-Identifier: MIT OR Apache-2.0
//! Passive host-side checks for nvidia.gb202-handoff, nvidia.gb202-reservations and nvidia.gb202-gsp.
//! CPU mappings and read-only PCI evidence cannot establish VRAM ownership or GPU visibility.

use makepad_os_core::abi::{FramebufferInfo, PhysMemKind, PhysMemRegion, VA_DMA_BASE, VA_HHDM_BASE, VA_WC_BASE};
use makepad_os_core::hal::PhysAddr;
use makepad_os_core::paging::{PTE_NX, PTE_PCD, PTE_PRESENT, PTE_PWT, PTE_USER, PTE_WRITABLE};
use makepad_os_core::pci::{PciBar, PciBridge, PciDeviceDesc, PCI_BAR_IO, PCI_BAR_UNASSIGNED, PCI_CMD_BUS_MASTER, PCI_CMD_MEM_SPACE, PCI_COMMAND};

const PAGE: u64 = 4096;

pub const fn is_pri_invalid(word: u32) -> bool {
    word == u32::MAX || word & 0xffff_0000 == 0xbadf_0000
}

pub const fn valid_mirror(word: u32) -> bool {
    word == 0x2b85_10de
}

pub const fn usable_fb_bytes(mib: u32) -> Result<u64, &'static str> {
    if is_pri_invalid(mib) || mib == 0 || mib > 1 << 20 {
        return Err("invalid GB202 usable framebuffer MiB");
    }
    Ok((mib as u64) << 20)
}

/// A zero magnitude can denote the unpopulated location. A PRI denial is
/// never evidence of a zero magnitude.
pub const fn legacy_fb_bytes(word: u32) -> Result<u64, &'static str> {
    if is_pri_invalid(word) { return Err("inaccessible legacy LOCAL_MEMORY_RANGE"); }
    let raw = (((word >> 4) & 0x3f) as u64) << (word & 15) << 20;
    Ok(if word & (1 << 30) != 0 { raw / 16 * 15 } else { raw })
}

pub const fn high_pri_fb_bytes(word: u32) -> Result<u64, &'static str> {
    if is_pri_invalid(word) { return Err("inaccessible high PRI LOCAL_MEMORY_RANGE"); }
    Ok((((word >> 4) & 0x00ff_ffff) as u64) << (word & 15) << 20)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wpr {
    pub lo: u64,
    pub hi: u64,
    pub active: bool,
}

pub const fn decode_wpr(lo: u32, hi: u32) -> Result<Wpr, &'static str> {
    if is_pri_invalid(lo) || is_pri_invalid(hi) { return Err("inaccessible GB202 WPR bounds"); }
    Ok(Wpr { lo: ((lo >> 4) as u64) << 12, hi: ((hi >> 4) as u64) << 12, active: hi >> 4 != 0 })
}

pub const VGA_MIN: u64 = 0x20000;
pub const VGA_MAX: u64 = 0x100000;

pub const fn vga_workspace_size(word: u32, fb_bytes: u64) -> Result<u64, &'static str> {
    if is_pri_invalid(word) { return Err("inaccessible GB202 VGA workspace"); }
    let base = ((word >> 8) as u64) << 16;
    if word & (1 << 3) != 0 && base < fb_bytes {
        let size = fb_bytes - base;
        if size >= VGA_MIN && size <= VGA_MAX { return Ok(size); }
    }
    Ok(VGA_MIN)
}

// The cold profile must represent the board size in both register formats,
// including the disabled WPR sentinel whose low address exceeds its high one.
const _: () = {
    const FB: u64 = 32 << 30;
    assert!(valid_mirror(0x2b85_10de));
    assert!(matches!(usable_fb_bytes(32768), Ok(FB)));
    assert!(matches!(legacy_fb_bytes((32 << 4) | 10), Ok(FB)));
    assert!(matches!(high_pri_fb_bytes(32768 << 4), Ok(FB)));
    assert!(matches!(decode_wpr(0xffff_fff0, 0), Ok(Wpr { lo: 0xff_ffff_f000, hi: 0, active: false })));
    assert!(matches!(vga_workspace_size(0, FB), Ok(VGA_MIN)));
};

fn memory(bar: &PciBar) -> bool {
    bar.size != 0 && bar.flags & PCI_BAR_IO == 0
}

/// Check each assigned memory aperture, including the part outside the scanout.
/// PCI I/O ports are in a different address space.
pub fn apertures<'a>(
    gpu: &'a PciDeviceDesc,
    peers: impl Iterator<Item = &'a PciDeviceDesc> + Clone,
    route: impl Iterator<Item = Option<PciBridge>>,
    regions: &[PhysMemRegion],
) -> Result<(usize, usize), &'static str> {
    let mut bars = 0;
    for (i, bar) in gpu.bars.iter().enumerate().filter(|(_, b)| memory(b)) {
        if bar.phys == 0 || bar.flags & PCI_BAR_UNASSIGNED != 0 || !bar.size.is_power_of_two() || bar.phys % bar.size != 0 {
            return Err("unassigned or misaligned memory BAR");
        }
        let end = bar.phys.checked_add(bar.size).ok_or("memory BAR wraps")?;
        let overlaps = |base: u64, size: u64| base < end && base.saturating_add(size) > bar.phys;
        if regions.iter().any(|r| r.kind == PhysMemKind::Usable as u32 && r.len != 0 && overlaps(r.base, r.len)) {
            return Err("memory BAR overlaps usable RAM");
        }
        let others = gpu.bars[..i].iter().chain(peers.clone().flat_map(|d| d.bars.iter()));
        if others.filter(|b| memory(b)).any(|b| b.phys != 0 && b.flags & PCI_BAR_UNASSIGNED == 0 && overlaps(b.phys, b.size)) {
            return Err("memory BAR overlaps another assigned BAR");
        }
        bars += 1;
    }
    let mut hops = 0;
    for hop in route {
        let bridge = hop.ok_or("missing upstream bridge")?;
        if !(bridge.secondary..=bridge.subordinate).contains(&gpu.addr.bus) || (hops == 0 && bridge.secondary != gpu.addr.bus) {
            return Err("GPU bus outside upstream route");
        }
        for b in gpu.bars.iter().filter(|b| memory(b)) {
            if !bridge.mem.holds(b.phys, b.size) && !bridge.pref.holds(b.phys, b.size) {
                return Err("memory BAR outside upstream route");
            }
        }
        hops += 1;
    }
    if hops == 0 { return Err("missing upstream bridge"); }
    Ok((bars, hops))
}

type Translation = Option<(PhysAddr, u64, bool)>;

/// Count additional direct-map aliases without ever touching the mapped memory.
/// The required leaf PAT indices describe CPU page tables only, not effective
/// memory types after MTRRs or device-side DMA visibility.
fn page(va: u64, pa: u64, cache: u64, translate: &mut impl FnMut(u64) -> Translation) -> Result<usize, &'static str> {
    let (actual, flags, huge) = translate(va).ok_or("missing CPU mapping")?;
    const PAT_4K: u64 = 1 << 7;
    let required = PTE_PRESENT | PTE_WRITABLE | PTE_NX;
    let mask = required | PTE_USER | PTE_PCD | PTE_PWT | PAT_4K;
    if huge || actual.0 != pa || flags & mask != (required | cache) {
        return Err("wrong physical page, permissions or PAT index");
    }
    // The loader rounds its last direct-map leaf up to a huge page.
    if pa < VA_DMA_BASE - VA_HHDM_BASE {
        if let Some((direct, _, _)) = translate(VA_HHDM_BASE + pa) {
            if direct.0 != pa { return Err("wrong direct map translation"); }
            return Ok(1);
        }
    }
    Ok(0)
}

pub fn scanout(
    fb: &FramebufferInfo, bar: PciBar, mut translate: impl FnMut(u64) -> Translation,
) -> Result<(u64, usize), &'static str> {
    // The loader maps full pages. Require containment even for the final partial page.
    let len = fb.size.checked_next_multiple_of(PAGE).ok_or("scanout length wraps")?;
    let end = fb.phys_base.checked_add(len).ok_or("scanout mapping wraps")?;
    if len == 0 || fb.phys_base % PAGE != 0 || fb.phys_base < bar.phys || end > bar.phys.checked_add(bar.size).ok_or("BAR1 wraps")? {
        return Err("scanout pages outside BAR1");
    }
    VA_WC_BASE.checked_add(len).ok_or("scanout VA wraps")?;
    let mut aliases = 0;
    for off in (0..len).step_by(PAGE as usize) {
        aliases += page(VA_WC_BASE + off, fb.phys_base + off, PTE_PWT, &mut translate)?;
    }
    Ok((len / PAGE, aliases))
}

pub fn register(va: u64, pa: u64, mut translate: impl FnMut(u64) -> Translation) -> Result<usize, &'static str> {
    page(va, pa, PTE_PCD | PTE_PWT, &mut translate)
}

pub fn valid_capability(cap: u16) -> bool {
    (0x40..=0xf0).contains(&cap) && cap & 3 == 0
}

/// nvidia.gb202-reservations, single-bridge route only. Keep the raw status
/// halves with the controls. Stop on the first inaccessible configuration word.
#[derive(Debug, PartialEq, Eq)]
pub struct Permissions {
    pub gpu: u32,
    pub bridge: u32,
    pub control: u32,
}

impl Permissions {
    pub fn observe(cap: u16, mut gpu: impl FnMut(u16) -> u32, bridge: impl FnOnce(u16) -> u32) -> Result<Self, &'static str> {
        if !valid_capability(cap) { return Err("invalid PCIe capability"); }
        let command = gpu(PCI_COMMAND);
        if command == u32::MAX { return Err("GPU Command/Status all ones"); }
        let bridge = bridge(PCI_COMMAND);
        if bridge == u32::MAX { return Err("bridge Command/Status all ones"); }
        let control = gpu(cap + 8);
        if control == u32::MAX { return Err("GPU Device Control/Status all ones"); }
        Ok(Self { gpu: command, bridge, control })
    }

    pub fn enables(&self) -> bool {
        let both = u32::from(PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER);
        self.gpu & self.bridge & both == both
    }

    pub fn relaxed(&self) -> bool { self.control & (1 << 4) != 0 }
    pub fn no_snoop(&self) -> bool { self.control & (1 << 11) != 0 }
    pub fn pending(&self) -> bool { self.control & (1 << 21) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::pci::PciWindow;

    #[test]
    fn passive_register_decoders_reject_pri_faults_and_impossible_capacity() {
        for bad in [0xbadf_0000, 0xbadf_4100, 0xbadf_ffff, u32::MAX] {
            assert!(is_pri_invalid(bad) && !valid_mirror(bad));
            assert!(usable_fb_bytes(bad).is_err());
            assert!(legacy_fb_bytes(bad).is_err() && high_pri_fb_bytes(bad).is_err());
            assert!(decode_wpr(0, bad).is_err() && decode_wpr(bad, 0).is_err());
            assert!(vga_workspace_size(bad, 32 << 30).is_err());
        }
        assert!(!valid_mirror(0x10de_2b85));
        assert!(usable_fb_bytes(0).is_err() && usable_fb_bytes((1 << 20) + 1).is_err());
        assert_eq!(usable_fb_bytes(1 << 20), Ok(1 << 40));
        assert_eq!(legacy_fb_bytes((1 << 30) | (32 << 4) | 10), Ok(30 << 30));
        assert_eq!(legacy_fb_bytes(1 << 10), Ok(0));
        assert_eq!(high_pri_fb_bytes((1 << 30) | (256 << 4) | 7), Ok(32 << 30));
    }

    #[test]
    fn wpr_and_vga_decode_upper_address_bits_and_ignore_low_flags() {
        assert_eq!(decode_wpr(0xffff_fff1, 15).unwrap(), Wpr { lo: 0xff_ffff_f000, hi: 0, active: false });
        assert_eq!(decode_wpr(0x700_0003, 0x800_0002).unwrap(), Wpr { lo: 28 << 30, hi: 32 << 30, active: true });
        assert!(decode_wpr(0xffff_fff0, 0x10).unwrap().active);
        let fb = 32u64 << 30;
        for (size, want) in [(0, VGA_MIN), (65536, VGA_MIN), (0x60000, 0x60000), (VGA_MAX, VGA_MAX), (0x110000, VGA_MIN)] {
            let reg = ((fb - size) >> 8) as u32;
            assert_eq!(vga_workspace_size(reg | 8, fb), Ok(want));
            assert_eq!(vga_workspace_size(reg, fb), Ok(VGA_MIN));
        }
    }

    #[test]
    fn checks_entire_apertures_and_every_ancestor() {
        let bar = |phys, size| PciBar { phys, size, ..Default::default() };
        let mut gpu = PciDeviceDesc::default();
        gpu.addr.bus = 3;
        gpu.bars[0] = bar(0x10000, 0x4000);
        gpu.bars[1] = bar(1 << 36, 1 << 34);
        gpu.bars[3] = bar((1 << 36) + (1 << 34), 1 << 25);
        gpu.bars[5] = PciBar { flags: PCI_BAR_IO, ..bar(0x4000, 0x80) };
        let bridge = PciBridge {
            secondary: 3, subordinate: 3,
            mem: PciWindow { base: 0x10000, end: 0x14000 },
            pref: PciWindow { base: 1 << 36, end: gpu.bars[3].phys + gpu.bars[3].size },
        };
        let parent = PciBridge { secondary: 1, ..bridge };
        let mut peer = PciDeviceDesc::default();
        peer.bars[0] = bar(0x14000, PAGE);
        let check = |device, peer, upstream, ram| {
            apertures(device, core::iter::once(peer), [Some(bridge), upstream].into_iter(), ram)
        };
        let ram = [PhysMemRegion::new(0, 0x10000, PhysMemKind::Usable)];
        assert_eq!(check(&gpu, &peer, Some(parent), &ram), Ok((3, 2)));
        let mut short = parent;
        short.pref.end -= PAGE;
        assert_eq!(check(&gpu, &peer, Some(short), &ram), Err("memory BAR outside upstream route"));
        assert_eq!(check(&gpu, &peer, None, &ram), Err("missing upstream bridge"));
        let overlap = [PhysMemRegion::new(parent.pref.end - PAGE, PAGE, PhysMemKind::Usable)];
        assert_eq!(check(&gpu, &peer, Some(parent), &overlap), Err("memory BAR overlaps usable RAM"));
        let mut conflict = peer;
        conflict.bars[0] = bar(gpu.bars[1].phys + (1 << 33), PAGE);
        assert_eq!(check(&gpu, &conflict, Some(parent), &ram), Err("memory BAR overlaps another assigned BAR"));
        let mut wrapped = gpu;
        wrapped.bars[3] = bar(u64::MAX - PAGE + 1, PAGE);
        assert_eq!(check(&wrapped, &peer, Some(parent), &ram), Err("memory BAR wraps"));
    }

    #[test]
    fn checks_live_page_attributes_and_aliases_without_reading_memory() {
        let rw = PTE_PRESENT | PTE_WRITABLE | PTE_NX;
        let wc = rw | PTE_PWT;
        let uc = wc | PTE_PCD;
        let bar = PciBar { phys: 1 << 35, size: 4 * PAGE, ..Default::default() };
        let fb = FramebufferInfo { phys_base: bar.phys + PAGE, size: PAGE + 1, ..Default::default() };
        let mapped = |va: u64| Some((PhysAddr(fb.phys_base + va.checked_sub(VA_WC_BASE)?), wc, false));
        assert_eq!(scanout(&fb, bar, mapped), Ok((2, 0)));
        assert_eq!(scanout(&fb, bar, |va| if va == VA_WC_BASE { mapped(va) } else { None }), Err("missing CPU mapping"));
        let short = PciBar { size: 2 * PAGE + 1, ..bar };
        assert_eq!(scanout(&fb, short, |_| panic!()), Err("scanout pages outside BAR1"));
        let reg = 0x400000;
        assert_eq!(register(0, reg, |va| match va {
            0 => Some((PhysAddr(reg), uc, false)),
            v if v == VA_HHDM_BASE + reg => Some((PhysAddr(reg), rw, true)),
            _ => panic!(),
        }), Ok(1));
        for (pa, flags, huge) in [(reg, wc, false), (reg, uc | PTE_USER, false), (reg, uc ^ PTE_NX, false),
                                  (reg, uc | 128, false), (reg, uc, true), (reg + PAGE, uc, false)] {
            assert!(register(0, reg, |_| Some((PhysAddr(pa), flags, huge))).is_err());
        }
    }

    #[test]
    fn permission_reads_are_bounded_and_keep_both_status_halves() {
        let mut reads = Vec::new();
        let observed = Permissions::observe(0xf0, |off| {
            reads.push(off);
            if off == 4 { 0x40100006 } else { 0x00200810 }
        }, |off| { assert_eq!(off, 4); 0x00100006 }).unwrap();
        assert_eq!(reads, [4, 0xf8]);
        assert_eq!(observed, Permissions { gpu: 0x40100006, bridge: 0x00100006, control: 0x00200810 });
        assert!(observed.enables() && observed.relaxed() && observed.no_snoop() && observed.pending());
        for command in [0, 2, 4] {
            let cleared = Permissions { gpu: 6, bridge: command, control: 0 };
            assert!(!cleared.enables() && !cleared.relaxed() && !cleared.no_snoop() && !cleared.pending());
            assert!(!Permissions { gpu: command, bridge: 6, control: 0 }.enables());
        }
        for cap in [0, 0x3c, 0x41, 0xf4, 0xfc] {
            assert!(Permissions::observe(cap, |_| panic!(), |_| panic!()).is_err());
        }
        assert!(Permissions::observe(0x40, |_| u32::MAX, |_| panic!()).is_err());
        assert!(Permissions::observe(0x40, |off| { assert_eq!(off, 4); 6 }, |_| u32::MAX).is_err());
        assert!(Permissions::observe(0x40, |off| if off == 4 { 6 } else { u32::MAX }, |_| 6).is_err());
    }
}
