//! PCI Express configuration space: ECAM addressing, the walk over the bus tree, bridge
//! windows, BAR sizing, power states, and the capability walks a driver needs (MSI, MSI-X,
//! Resizable BAR). Reads and writes go through `ConfigAccess`, so the same code runs over the
//! kernel's ECAM mapping, over a mock device and over a byte buffer in host tests.
//! `PciDeviceDesc` is the `KernelPalTable` v4 record the kernel hands the JIT image.

pub mod assignment;
pub mod reset;

pub const PCI_VENDOR_NVIDIA: u16 = 0x10DE;
pub const PCI_VENDOR_AMD: u16 = 0x1002;
pub const PCI_VENDOR_AMD_FCH: u16 = 0x1022;
pub const PCI_VENDOR_INTEL: u16 = 0x8086;
pub const PCI_CLASS_DISPLAY: u8 = 0x03;

/// Identify the active firmware scanout without assuming that it begins at
/// the bottom of the display controller's memory aperture.
pub fn framebuffer_offset(bar: PciBar, fb: &crate::abi::FramebufferInfo) -> Option<u64> {
    if fb.present == 0 || fb.bpp != 32 || fb.width == 0 || fb.height == 0 || fb.stride_pixels < fb.width
        || bar.phys == 0 || bar.flags & (PCI_BAR_UNASSIGNED | PCI_BAR_IO) != 0
    {
        return None;
    }
    let bytes = u64::from(fb.stride_pixels).checked_mul(u64::from(fb.height))?.checked_mul(4)?;
    let offset = fb.phys_base.checked_sub(bar.phys)?;
    (bytes <= fb.size && fb.phys_base.checked_add(fb.size)? <= bar.phys.checked_add(bar.size)?).then_some(offset)
}
pub const PCI_CMD_MEM_SPACE: u16 = 1 << 1;
pub const PCI_CMD_BUS_MASTER: u16 = 1 << 2;
pub const PCI_CMD_INTX_DISABLE: u16 = 1 << 10;

pub const PCI_CAP_ID_PM: u8 = 0x01;
pub const PCI_CAP_ID_MSI: u8 = 0x05;
pub const PCI_CAP_ID_EXP: u8 = 0x10;
pub const PCI_CAP_ID_MSIX: u8 = 0x11;
pub const PCI_EXT_CAP_ID_ACS: u16 = 0x000D;
pub const PCI_EXT_CAP_ID_REBAR: u16 = 0x0015;

pub use makepad_os_abi::pci::*;

/// Configuration-space registers (type 0 header).
pub const PCI_VENDOR_ID: u16 = 0x00;
pub const PCI_COMMAND: u16 = 0x04;
pub const PCI_CLASS_REV: u16 = 0x08;
/// The cache line size (0x0C) and latency timer (0x0D) share a word.
pub const PCI_CACHE_LINE: u16 = 0x0C;
pub const PCI_HEADER_TYPE: u16 = 0x0E;
pub const PCI_BAR0: u16 = 0x10;
pub const PCI_CAP_PTR: u16 = 0x34;
pub const PCI_INTERRUPT_LINE: u16 = 0x3C;
/// Type 1 header (a PCI-to-PCI bridge): its bus numbers and the two memory windows it passes
/// down. Each window is a 16-bit base and a 16-bit limit, in units of 1 MiB; the prefetchable
/// one may carry upper halves.
pub const PCI_BRIDGE_BUSES: u16 = 0x18;
pub const PCI_BRIDGE_MEM_WINDOW: u16 = 0x20;
pub const PCI_BRIDGE_PREF_WINDOW: u16 = 0x24;
pub const PCI_BRIDGE_PREF_BASE_HI: u16 = 0x28;
pub const PCI_BRIDGE_PREF_LIMIT_HI: u16 = 0x2C;
pub const PCI_HEADER_KIND_MASK: u8 = 0x7F;
pub const PCI_HEADER_MULTI_FUNCTION: u8 = 0x80;
pub const PCI_HEADER_KIND_BRIDGE: u8 = 1;
/// The power-management capability's control and status register (at cap + 4): the power
/// state in bits 1:0 (0 is D0, 3 is D3hot), "no soft reset" in bit 3, and the wake-event
/// status in bit 15, which a write of 1 clears.
pub const PCI_PM_CTRL: u16 = 4;
pub const PCI_PM_STATE_MASK: u16 = 3;
pub const PCI_PM_PME_STATUS: u16 = 1 << 15;
/// What a function needs after it was told to leave D3hot before it answers again.
pub const PCI_PM_D3_DELAY_US: u64 = 10_000;
pub const PCI_EXT_CAP_BASE: u16 = 0x100;
pub const PCI_CONFIG_SPACE_LEN: u16 = 0x1000;

/// MSI-X: message control (at cap + 2), table and PBA (at cap + 4, cap + 8), entry layout.
pub const MSIX_CTRL_ENABLE: u16 = 1 << 15;
pub const MSIX_CTRL_FUNCTION_MASK: u16 = 1 << 14;
pub const MSIX_ENTRY_LEN: u32 = 16;
pub const MSIX_ENTRY_ADDR_LO: u32 = 0;
pub const MSIX_ENTRY_ADDR_HI: u32 = 4;
pub const MSIX_ENTRY_DATA: u32 = 8;
pub const MSIX_ENTRY_VECTOR_CTRL: u32 = 12;
pub const MSIX_ENTRY_CTRL_MASKED: u32 = 1;
/// MSI: message control enable bit and 64-bit capable flag.
pub const MSI_CTRL_ENABLE: u16 = 1 << 0;
pub const MSI_CTRL_64BIT: u16 = 1 << 7;

/// Devices per bus and functions per device in ECAM.
pub const PCI_DEVICES: u8 = 32;
pub const PCI_FUNCTIONS: u8 = 8;
/// Bytes of ECAM one bus takes: 32 devices x 8 functions x 4 KiB.
pub const ECAM_BUS_LEN: u64 = 1 << 20;


/// Byte offset of a function's 4 KiB configuration space inside its segment's ECAM window,
/// counted from the window's first bus (`bus_start`).
pub const fn ecam_offset(bus_start: u8, bus: u8, dev: u8, func: u8) -> u64 {
    ((bus.wrapping_sub(bus_start) as u64) << 20) | ((dev as u64 & 31) << 15) | ((func as u64 & 7) << 12)
}

/// One function's configuration space.
pub trait ConfigAccess {
    fn read32(&self, offset: u16) -> u32;
    fn write32(&self, offset: u16, value: u32);
    fn read16(&self, offset: u16) -> u16 {
        (self.read32(offset & !3) >> ((offset & 2) * 8)) as u16
    }
    fn read8(&self, offset: u16) -> u8 {
        (self.read32(offset & !3) >> ((offset & 3) * 8)) as u8
    }
    fn write16(&self, offset: u16, value: u16) {
        let shift = (offset & 2) * 8;
        let old = self.read32(offset & !3);
        self.write32(offset & !3, (old & !(0xFFFF << shift)) | (u32::from(value) << shift));
    }
}

/// Enable only the requested traffic on a path through a bridge or endpoint.
/// A 32-bit write with zero STATUS prevents acknowledging pending RW1C bits.
pub fn enable_traffic(cfg: &impl ConfigAccess, memory: bool, master: bool) -> bool {
    let bits = if memory { PCI_CMD_MEM_SPACE } else { 0 }
        | if master { PCI_CMD_BUS_MASTER } else { 0 };
    let command = cfg.read16(PCI_COMMAND);
    if command == u16::MAX {
        return false;
    }
    if command & bits == bits {
        return true;
    }
    cfg.write32(PCI_COMMAND, u32::from(command | bits));
    let after = cfg.read16(PCI_COMMAND);
    after != u16::MAX && after & bits == bits
}

impl<T: ConfigAccess + ?Sized> ConfigAccess for &T {
    fn read32(&self, offset: u16) -> u32 {
        (**self).read32(offset)
    }
    fn write32(&self, offset: u16, value: u32) {
        (**self).write32(offset, value)
    }
    // Forwarded so an accessor's own sub-dword handling (e.g. RW1C-safe 16-bit writes) is kept
    // when it is passed by reference.
    fn read16(&self, offset: u16) -> u16 {
        (**self).read16(offset)
    }
    fn read8(&self, offset: u16) -> u8 {
        (**self).read8(offset)
    }
    fn write16(&self, offset: u16, value: u16) {
        (**self).write16(offset, value)
    }
}

/// The offset of standard capability `id`, or 0. Bounded: a list that loops or points outside
/// the header area ends the walk instead of hanging it.
pub fn find_cap(cfg: &impl ConfigAccess, id: u8) -> u8 {
    if cfg.read16(0x06) & (1 << 4) == 0 {
        return 0; // no capability list
    }
    let mut at = cfg.read8(PCI_CAP_PTR) & !3;
    for _ in 0..48 {
        if at < 0x40 {
            return 0;
        }
        let header = cfg.read16(u16::from(at));
        if header as u8 == id {
            return at;
        }
        at = (header >> 8) as u8 & !3;
    }
    0
}

/// The offset of extended capability `id`, or 0. Bounded like `find_cap`.
pub fn find_ext_cap(cfg: &impl ConfigAccess, id: u16) -> u16 {
    let mut at = PCI_EXT_CAP_BASE;
    for _ in 0..((PCI_CONFIG_SPACE_LEN - PCI_EXT_CAP_BASE) / 4) {
        let header = cfg.read32(at);
        if header == 0 || header == u32::MAX {
            return 0;
        }
        if header as u16 == id {
            return at;
        }
        let next = ((header >> 20) & 0xFFC) as u16;
        if next < PCI_EXT_CAP_BASE || next <= at {
            return 0; // a backward link would loop
        }
        at = next;
    }
    0
}

/// PCIe Access Control Services. The capability advertises support, while
/// the control register determines how the port actually routes traffic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcsCap {
    pub capability: u16,
    pub control: u16,
}

impl AcsCap {
    pub fn source_validation(self) -> bool { self.control & 1 != 0 }
    pub fn p2p_request_redirect(self) -> bool { self.control & (1 << 2) != 0 }
    pub fn p2p_completion_redirect(self) -> bool { self.control & (1 << 3) != 0 }
    pub fn upstream_forwarding(self) -> bool { self.control & (1 << 4) != 0 }
}

pub fn read_acs(cfg: &impl ConfigAccess) -> Option<AcsCap> {
    let at = find_ext_cap(cfg, PCI_EXT_CAP_ID_ACS);
    if at == 0 || at + 8 > PCI_CONFIG_SPACE_LEN {
        return None;
    }
    let word = cfg.read32(at + 4);
    Some(AcsCap { capability: word as u16, control: (word >> 16) as u16 })
}

/// Sizes and decodes BAR `index` (writes all ones, reads the mask back, restores the BAR).
/// Memory decoding must be off while it runs. Returns the BAR and how many slots it took (2 for
/// a 64-bit BAR, 1 otherwise, 0 past the end).
pub fn probe_bar(cfg: &impl ConfigAccess, index: usize) -> (PciBar, usize) {
    if index >= PCI_MAX_BARS {
        return (PciBar::default(), 0);
    }
    let reg = PCI_BAR0 + 4 * index as u16;
    let low = cfg.read32(reg);
    if low & 1 != 0 {
        cfg.write32(reg, u32::MAX);
        let mask = cfg.read32(reg) & !3;
        cfg.write32(reg, low);
        let size = (!mask).wrapping_add(1) as u64 & 0xFFFF;
        return (PciBar { phys: u64::from(low & !3), size, flags: PCI_BAR_IO, _pad: 0 }, 1);
    }
    let is64 = (low >> 1) & 3 == 2 && index + 1 < PCI_MAX_BARS;
    let prefetch = if low & 8 != 0 { PCI_BAR_PREFETCH } else { 0 };
    cfg.write32(reg, u32::MAX);
    let mask_lo = cfg.read32(reg) & !0xF;
    cfg.write32(reg, low);
    let (phys, mask) = if is64 {
        let high = cfg.read32(reg + 4);
        cfg.write32(reg + 4, u32::MAX);
        let mask_hi = cfg.read32(reg + 4);
        cfg.write32(reg + 4, high);
        (u64::from(low & !0xF) | u64::from(high) << 32, u64::from(mask_lo) | u64::from(mask_hi) << 32)
    } else {
        (u64::from(low & !0xF), u64::from(mask_lo) | 0xFFFF_FFFF_0000_0000)
    };
    let size = if mask_lo == 0 && (!is64 || mask >> 32 == 0) { 0 } else { (!mask).wrapping_add(1) };
    let bar = PciBar { phys, size, flags: if is64 { PCI_BAR_64BIT } else { 0 } | prefetch, _pad: 0 };
    (bar, if is64 { 2 } else { 1 })
}

/// Reads a function's identity, interrupt capabilities and BARs. Memory decoding is switched
/// off while the BARs are sized and put back as it was.
pub fn describe(cfg: &impl ConfigAccess, addr: PciAddr) -> PciDeviceDesc {
    let id = cfg.read32(PCI_VENDOR_ID);
    let class_rev = cfg.read32(PCI_CLASS_REV);
    let int = cfg.read32(PCI_INTERRUPT_LINE);
    let mut d = PciDeviceDesc {
        addr,
        vendor_id: id as u16,
        device_id: (id >> 16) as u16,
        class: (class_rev >> 24) as u8,
        subclass: (class_rev >> 16) as u8,
        prog_if: (class_rev >> 8) as u8,
        rev_id: class_rev as u8,
        irq_line: int as u8,
        irq_pin: (int >> 8) as u8,
        ..PciDeviceDesc::default()
    };
    d.msi_cap = find_cap(cfg, PCI_CAP_ID_MSI);
    d.msix_cap = find_cap(cfg, PCI_CAP_ID_MSIX);
    if d.msix_cap != 0 {
        let at = u16::from(d.msix_cap);
        d.msix_table_size = (cfg.read16(at + 2) & 0x7FF) + 1;
        let table = cfg.read32(at + 4);
        let pba = cfg.read32(at + 8);
        d.msix_table_bir = (table & 7) as u8;
        d.msix_table_offset = table & !7;
        d.msix_pba_bir = (pba & 7) as u8;
        d.msix_pba_offset = pba & !7;
    }
    d.rebar_cap = find_ext_cap(cfg, PCI_EXT_CAP_ID_REBAR);
    if cfg.read8(PCI_HEADER_TYPE) & PCI_HEADER_KIND_MASK == 0 {
        let command = cfg.read16(PCI_COMMAND);
        cfg.write32(PCI_COMMAND, u32::from(command & !(PCI_CMD_MEM_SPACE | 1)));
        let mut index = 0;
        while index < PCI_MAX_BARS {
            let (bar, used) = probe_bar(cfg, index);
            d.bars[index] = bar;
            index += used.max(1);
        }
        cfg.write32(PCI_COMMAND, u32::from(command));
    }
    d
}

/// A range of bus addresses a bridge passes down: `[base, end)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PciWindow {
    pub base: u64,
    pub end: u64,
}

impl PciWindow {
    /// A window the bridge keeps closed (its base lies above its limit).
    pub const CLOSED: Self = Self { base: 0, end: 0 };

    pub fn holds(&self, base: u64, size: u64) -> bool {
        size != 0 && base >= self.base && base.checked_add(size).is_some_and(|end| end <= self.end)
    }
}

/// What a PCI-to-PCI bridge says about the buses behind it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PciBridge {
    pub secondary: u8,
    pub subordinate: u8,
    pub mem: PciWindow,
    pub pref: PciWindow,
}

/// Reads a type 1 header's bus numbers and memory windows. `None` for any other header. Only
/// reads: a bridge's own registers and BARs are left exactly as the firmware set them.
pub fn read_bridge(cfg: &impl ConfigAccess) -> Option<PciBridge> {
    if cfg.read8(PCI_HEADER_TYPE) & PCI_HEADER_KIND_MASK != PCI_HEADER_KIND_BRIDGE {
        return None;
    }
    let buses = cfg.read32(PCI_BRIDGE_BUSES);
    let window = |low: u32, base_hi: u64, limit_hi: u64| {
        let base = u64::from(low & 0xFFF0) << 16 | base_hi << 32;
        let limit = u64::from(low >> 16 & 0xFFF0) << 16 | 0xF_FFFF | limit_hi << 32;
        if base > limit {
            PciWindow::CLOSED
        } else {
            PciWindow { base, end: limit + 1 }
        }
    };
    let pref = cfg.read32(PCI_BRIDGE_PREF_WINDOW);
    // Bit 0 of the prefetchable base says the window is 64 bits wide.
    let (pref_base_hi, pref_limit_hi) = if pref & 0xF == 1 { (u64::from(cfg.read32(PCI_BRIDGE_PREF_BASE_HI)), u64::from(cfg.read32(PCI_BRIDGE_PREF_LIMIT_HI))) } else { (0, 0) };
    Some(PciBridge {
        secondary: (buses >> 8) as u8,
        subordinate: (buses >> 16) as u8,
        mem: window(cfg.read32(PCI_BRIDGE_MEM_WINDOW), 0, 0),
        pref: window(pref, pref_base_hi, pref_limit_hi),
    })
}

/// Flags every memory BAR of `desc` the firmware left without a usable address: address 0, or,
/// for a function behind `parent`, an address outside both of the bridge's memory windows.
/// Returns how many it flagged. I/O BARs are not judged (nothing maps them).
pub fn mark_unassigned_bars(desc: &mut PciDeviceDesc, parent: Option<&PciBridge>) -> usize {
    let mut flagged = 0;
    for bar in desc.bars.iter_mut().filter(|b| b.size != 0 && b.flags & PCI_BAR_IO == 0) {
        let reachable = bar.phys != 0 && parent.is_none_or(|p| p.mem.holds(bar.phys, bar.size) || p.pref.holds(bar.phys, bar.size));
        if !reachable {
            bar.flags |= PCI_BAR_UNASSIGNED;
            flagged += 1;
        }
    }
    flagged
}

/// Walks the bus tree from bus `root`: every function on it, and through each type 1 header
/// the bus behind that bridge, never past `last_bus` (the end of the ECAM window).
///
/// `cfg_of(bus, dev, func)` gives a function's configuration space. `visit` is called once
/// per function that answers, a bridge before anything behind it, with the handle `visit`
/// returned for the bridge the function sits behind (`None` on the root bus); what it returns
/// is that function's own handle. Returns the number of functions visited.
///
/// A bus is walked at most once and only when its number is higher than the bus its bridge
/// sits on, so a bridge whose bus numbers the firmware left unset or wrong ends its branch
/// instead of looping. Cost: 32 reads per walked bus that is empty, and no access at all to a
/// bus no bridge leads to.
pub fn walk_buses<C: ConfigAccess, H: Copy>(root: u8, last_bus: u8, cfg_of: impl Fn(u8, u8, u8) -> Option<C>, mut visit: impl FnMut(PciAddr, &C, Option<H>) -> H) -> usize {
    let mut queue = [(0u8, None::<H>); 256];
    let mut walked = [0u64; 4];
    let (mut head, mut tail, mut seen) = (0, 1, 0);
    queue[0] = (root, None);
    walked[usize::from(root >> 6)] |= 1 << (root & 63);
    while head < tail {
        let (bus, parent) = queue[head];
        head += 1;
        for dev in 0..PCI_DEVICES {
            for func in 0..PCI_FUNCTIONS {
                let Some(cfg) = cfg_of(bus, dev, func) else { break };
                if cfg.read32(PCI_VENDOR_ID) as u16 == 0xFFFF {
                    if func == 0 {
                        break;
                    }
                    continue;
                }
                let handle = visit(PciAddr::new(0, bus, dev, func), &cfg, parent);
                seen += 1;
                if let Some(bridge) = read_bridge(&cfg) {
                    let next = bridge.secondary;
                    let fresh = walked[usize::from(next >> 6)] & 1 << (next & 63) == 0;
                    if next > bus && next <= last_bus && fresh {
                        walked[usize::from(next >> 6)] |= 1 << (next & 63);
                        queue[tail] = (next, Some(handle));
                        tail += 1;
                    }
                }
                if func == 0 && cfg.read8(PCI_HEADER_TYPE) & PCI_HEADER_MULTI_FUNCTION == 0 {
                    break; // a single-function device
                }
            }
        }
    }
    seen
}

/// The power state in a function's power-management capability at `pm_cap`: 0 (D0) to 3
/// (D3hot). A function without the capability is always in D0.
pub fn power_state(cfg: &impl ConfigAccess, pm_cap: u8) -> u8 {
    if pm_cap == 0 {
        return 0;
    }
    (cfg.read16(u16::from(pm_cap) + PCI_PM_CTRL) & PCI_PM_STATE_MASK) as u8
}

/// Request D3hot on an already quiescent endpoint. Keep PME enable and the
/// data selector unchanged and write zero to the write-one-to-clear status.
pub fn request_d3hot(cfg: &impl ConfigAccess, pm_cap: u8) -> bool {
    if pm_cap == 0 || cfg.read16(PCI_COMMAND) & PCI_CMD_BUS_MASTER != 0 {
        return false;
    }
    let at = u16::from(pm_cap) + PCI_PM_CTRL;
    let ctrl = cfg.read16(at);
    if ctrl == u16::MAX {
        return false;
    }
    cfg.write16(at, (ctrl & !PCI_PM_PME_STATUS) | PCI_PM_STATE_MASK);
    true
}

/// The header registers a function may lose when it comes back from D3hot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PciSavedHeader {
    command: u16,
    latency_and_cache_line: u16,
    irq_line: u8,
    bars: [u32; PCI_MAX_BARS],
}

impl PciSavedHeader {
    pub fn capture(cfg: &impl ConfigAccess) -> Self {
        let mut saved = Self {
            command: cfg.read16(PCI_COMMAND),
            latency_and_cache_line: cfg.read16(PCI_CACHE_LINE),
            irq_line: cfg.read8(PCI_INTERRUPT_LINE),
            bars: [0; PCI_MAX_BARS],
        };
        if cfg.read8(PCI_HEADER_TYPE) & PCI_HEADER_KIND_MASK == 0 {
            for (i, bar) in saved.bars.iter_mut().enumerate() {
                *bar = cfg.read32(PCI_BAR0 + 4 * i as u16);
            }
        }
        saved
    }
}

/// Starts a function's way back to D0 and returns the header registers to put back once
/// `PCI_PM_D3_DELAY_US` passed (`finish_power_on`). `None` when it is in D0 already. The
/// wake-event status bit is written as 0, so a pending event is not cleared.
pub fn begin_power_on(cfg: &impl ConfigAccess, pm_cap: u8) -> Option<PciSavedHeader> {
    if power_state(cfg, pm_cap) == 0 {
        return None;
    }
    let saved = PciSavedHeader::capture(cfg);
    let at = u16::from(pm_cap) + PCI_PM_CTRL;
    let ctrl = cfg.read16(at);
    cfg.write16(at, ctrl & !(PCI_PM_STATE_MASK | PCI_PM_PME_STATUS));
    Some(saved)
}

/// Puts back what `begin_power_on` saved: a function without "no soft reset" comes out of
/// D3hot with its BARs and command register cleared. The BARs go in with decoding off, the
/// command register last. True when the function is in D0 now.
pub fn finish_power_on(cfg: &impl ConfigAccess, pm_cap: u8, saved: &PciSavedHeader) -> bool {
    if power_state(cfg, pm_cap) != 0 {
        return false;
    }
    // COMMAND shares its dword with STATUS, whose bits a write of 1 clears: write zeros there.
    cfg.write32(PCI_COMMAND, u32::from(saved.command & !(PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER | 1)));
    if cfg.read8(PCI_HEADER_TYPE) & PCI_HEADER_KIND_MASK == 0 {
        for (i, &bar) in saved.bars.iter().enumerate() {
            let reg = PCI_BAR0 + 4 * i as u16;
            if cfg.read32(reg) != bar {
                cfg.write32(reg, bar);
            }
        }
    }
    cfg.write16(PCI_CACHE_LINE, saved.latency_and_cache_line);
    let int = cfg.read32(PCI_INTERRUPT_LINE);
    cfg.write32(PCI_INTERRUPT_LINE, (int & !0xFF) | u32::from(saved.irq_line));
    cfg.write32(PCI_COMMAND, u32::from(saved.command));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::RefCell;

    /// A function's configuration space as plain bytes, with BAR masks like real decoders.
    struct Fake {
        space: RefCell<[u32; 1024]>,
        bar_masks: [u32; 6],
    }

    impl ConfigAccess for Fake {
        fn read32(&self, offset: u16) -> u32 {
            self.space.borrow()[offset as usize / 4]
        }
        fn write32(&self, offset: u16, value: u32) {
            let i = offset as usize / 4;
            let mut s = self.space.borrow_mut();
            if offset == PCI_COMMAND {
                // STATUS has read-only capability bits and write-one-to-clear errors.
                s[i] = (s[i] & 0xFFFF_0000 & !(value & 0xF900_0000)) | (value & 0xFFFF);
            } else if (4..10).contains(&i) {
                let mask = self.bar_masks[i - 4];
                let low = s[i] & !mask & 0xF;
                s[i] = (value & mask) | if mask & 0xF == 0 { low } else { 0 };
            } else {
                s[i] = value;
            }
        }
    }

    #[test]
    fn scanout_requires_the_entire_pitched_framebuffer_inside_an_assigned_bar() {
        let mut bar = PciBar { phys: 1 << 36, size: 1 << 28, flags: PCI_BAR_64BIT, _pad: 0 };
        let size = 4 * 2048 * 1080;
        let mut fb = crate::abi::FramebufferInfo { present: 1, phys_base: bar.phys + bar.size - size,
            size, width: 1920, height: 1080, stride_pixels: 2048, bpp: 32, ..Default::default() };
        assert_eq!(framebuffer_offset(bar, &fb), Some(bar.size - size));
        fb.phys_base += 1;
        assert_eq!(framebuffer_offset(bar, &fb), None);
        fb.phys_base = bar.phys;
        fb.size -= 1;
        assert_eq!(framebuffer_offset(bar, &fb), None);
        fb.size = size;
        bar.flags |= PCI_BAR_UNASSIGNED;
        assert_eq!(framebuffer_offset(bar, &fb), None);
        bar.flags = PCI_BAR_64BIT;
        bar.phys = u64::MAX - size;
        fb.phys_base = bar.phys;
        assert_eq!(framebuffer_offset(bar, &fb), None);
    }

    #[test]
    fn enable_traffic_preserves_shared_paths_and_never_echoes_status() {
        let port = device();
        port.space.borrow_mut()[1] = 0x8010_0401;
        assert!(enable_traffic(&port, true, false));
        assert_eq!(port.read32(PCI_COMMAND), 0x8010_0403);
        assert!(enable_traffic(&port, false, true));
        assert_eq!(port.read32(PCI_COMMAND), 0x8010_0407);
        assert!(enable_traffic(&port, true, false));
        assert_eq!(port.read32(PCI_COMMAND), 0x8010_0407, "already enabled");
        port.space.borrow_mut()[1] = u32::MAX;
        assert!(!enable_traffic(&port, true, true));
    }

    #[test]
    fn pci_reset_flr_preserves_the_header_and_checks_traffic_before_and_after() {
        use reset::Reset;
        let f = device();
        f.write32(0x64, 1 << 28);
        f.write32(0x68, 0x8000_0004);
        f.write32(PCI_COMMAND, 0x406);
        assert!(Reset::Function.run(&f, None, |_| panic!()).is_err());
        f.write32(PCI_COMMAND, 0x402);
        f.write32(0x68, 1 << 21);
        assert!(Reset::Function.run(&f, None, |_| panic!()).is_err());
        f.write32(0x68, 0x8000_0004);
        let before = PciSavedHeader::capture(&f);
        let reset = Reset::select(&f, false, Some(2000)).unwrap();
        assert_eq!(reset, Reset::Function);
        assert!(Reset::select(&f, true, None).is_err());
        reset.run(&f, None, |us| {
            assert_eq!(us, 100_000);
            assert_eq!(f.read32(0x68), 0x8004, "never echo status bits");
            f.write32(0x68, 0);
            f.write32(PCI_COMMAND, 0);
            f.write32(PCI_BAR0, 0);
            true
        }).unwrap();
        assert_eq!(PciSavedHeader::capture(&f), before);
        assert!(reset.run(&f, None, |_| false).is_err());
        assert!(reset.run(&f, None, |_| {
            f.write32(0x68, 0);
            f.write32(PCI_COMMAND, 4);
            true
        }).is_err());
    }

    #[test]
    fn pci_reset_sbr_requires_sole_ownership_and_releases_the_line_on_failure() {
        use reset::Reset;
        let f = device();
        let port = device();
        f.write32(PCI_COMMAND, 0x402);
        f.write32(0x64, 0);
        port.write32(0x0c, 1 << 16);
        port.write32(0x6c, 1 << 20);
        port.write32(0x70, 1 << 29);
        assert!(Reset::select(&f, false, None).is_err());
        let reset = Reset::select(&f, false, Some(2_000)).unwrap();
        assert!(reset.run(&f, None, |_| panic!()).is_err());
        let mut intervals = [2_000, 100_000, 100_000].into_iter();
        reset.run(&f, Some(&port), |us| {
            assert_eq!(intervals.next(), Some(us));
            assert_eq!(port.read16(0x3e) & 64 != 0, us == 2_000);
            true
        }).unwrap();
        assert!(intervals.next().is_none());
        assert!(reset.run(&f, Some(&port), |_| false).is_err());
        assert_eq!(port.read16(0x3e) & 64, 0);
        port.write32(0x70, 0);
        assert!(reset.check_port(&port).is_err());
        assert!(reset.run(&f, Some(&port), |_| panic!("unavailable link must fail before reset")).is_err());
        port.write32(0x70, 1 << 29);
        assert!(reset.run(&f, Some(&port), |_| { port.write32(0x70, 0); true }).is_err());
        f.write32(0x64, 1 << 28);
        assert_eq!(Reset::select(&f, true, Some(2_000)).unwrap(), reset);
    }

    #[test]
    fn pci_assignment_rechecks_identity_routes_and_addresses() {
        let f = device();
        let d = describe(&f, PciAddr::new(0, 7, 0, 0));
        assignment::check_endpoint(&f, &d).unwrap();
        for (reg, bad) in [(0, 0), (0x0c, 1 << 23), (PCI_COMMAND, 4), (0x84, 0),
            (0x80, 0x0003_4011), (0x80, 0x0003_8111), (0x60, 0x0002_6410),
            (0x64, 1 << 3), (0x100, 0x1001_0001), (0x200, 0x0001_0010), (0x10, 0)] {
            let old = f.read32(reg);
            f.write32(reg, bad);
            assert!(assignment::check_endpoint(&f, &d).is_err(), "reg {reg:#x}");
            f.write32(reg, old);
        }
        let port = device();
        port.write32(0x0c, 1 << 16);
        port.write32(PCI_COMMAND, 6);
        port.write32(0x60, 0x0042_8010);
        port.write32(0x100, 0x0001_000d);
        port.write32(PCI_BRIDGE_BUSES, 0x070700);
        port.write32(PCI_BRIDGE_MEM_WINDOW, 0xc1f0_c000);
        port.write32(PCI_BRIDGE_PREF_WINDOW, 0xe2f1_e201);
        port.write32(PCI_BRIDGE_PREF_BASE_HI, 1);
        port.write32(PCI_BRIDGE_PREF_LIMIT_HI, 1);
        for bad in [0x0000_000f, 0x004f_004f, 0x000d_000f] {
            port.write32(0x104, bad);
            assert!(assignment::check_root(&port, &d).is_err());
        }
        port.write32(0x104, 0x000f_000f);
        assignment::check_root(&port, &d).unwrap();
        port.write32(PCI_BRIDGE_BUSES, 0x080700);
        assert!(assignment::check_root(&port, &d).is_err());
        let mut p = PciDeviceDesc { vendor_id: PCI_VENDOR_INTEL, device_id: 0x4022,
            addr: PciAddr::new(0, 0, 2, 0), class: 6, subclass: 4, ..Default::default() };
        assert_eq!(reset::bridge_assertion_us(&p), Some(2000));
        p.addr.func = 1;
        assert_eq!(reset::bridge_assertion_us(&p), None);
        p.addr.func = 0;
        p.device_id = 0x3605;
        assert_eq!(reset::bridge_assertion_us(&p), Some(2000));
        p.device_id = 0x4023;
        assert_eq!(reset::bridge_assertion_us(&p), None);
    }

    fn device() -> Fake {
        let mut s = [0u32; 1024];
        s[0] = 0x2B85_10DE;
        s[1] = 0x0010_0000; // capability list
        s[2] = 0x0300_00A1;
        s[3] = 0;
        // BAR0: 16 MiB 32-bit at 0xC000_0000; BAR1: 16 MiB 64-bit prefetchable at
        // 0x1_E200_0000; BAR3: 1 MiB 64-bit at 0xC100_0000; BAR5: 128-byte I/O.
        s[4] = 0xC000_0000;
        s[5] = 0xE200_000C;
        s[6] = 0x0000_0001;
        s[7] = 0xC100_0004;
        s[8] = 0;
        s[9] = 0x0000_E001;
        s[15] = 0x0000_010B;
        // Capabilities: 0x40 MSI -> 0x60 PCIe -> 0x80 MSI-X (4 vectors, table BAR0+0xF00000,
        // PBA BAR0+0xF01000) -> end.
        s[0x34 / 4] = 0x40;
        s[0x40 / 4] = 0x0080_6005;
        s[0x60 / 4] = 0x0002_8010;
        s[0x80 / 4] = 0x0003_0011;
        s[0x84 / 4] = 0x00F0_0000;
        s[0x88 / 4] = 0x00F0_1000;
        // Extended: 0x100 (id 1) -> 0x200 ReBAR -> end.
        s[0x100 / 4] = 0x2001_0001;
        s[0x200 / 4] = 0x0001_0015;
        let masks = [0xFF00_0000, 0xFF00_000C, 0xFFFF_FFFF, 0xFFF0_0004, 0xFFFF_FFFF, 0xFFFF_FF81];
        Fake { space: RefCell::new(s), bar_masks: masks }
    }

    #[test]
    fn acs_cap_decode_and_p2p_redirect_bits() {
        let dev = device();
        assert_eq!(read_acs(&dev), None);
        dev.write32(0x200, 0x0001_000D);
        for control in [0u16, 1, 2, 4, 8, 16, 0x1D] {
            dev.write32(0x204, u32::from(control) << 16 | 0x001F);
            let acs = read_acs(&dev).unwrap();
            assert_eq!((acs.capability, acs.control), (0x1F, control));
            assert_eq!(acs.source_validation(), control & 1 != 0);
            assert_eq!(acs.p2p_request_redirect(), control & 4 != 0);
            assert_eq!(acs.p2p_completion_redirect(), control & 8 != 0);
            assert_eq!(acs.upstream_forwarding(), control & 16 != 0);
        }
        dev.write32(0x100, 0xFFC1_0001);
        dev.write32(0xFFC, 0x0001_000D);
        assert_eq!(read_acs(&dev), None, "truncated ACS cannot read past ECAM");
    }

    #[test]
    fn d3hot_requires_quiescence_and_preserves_pm_control() {
        let dev = device();
        dev.write32(0x40, 0x0003_6001);
        dev.write32(0x44, 0x1234_8508);
        let pm = find_cap(&dev, PCI_CAP_ID_PM);
        assert!(!request_d3hot(&dev, 0));
        dev.write16(PCI_COMMAND, PCI_CMD_BUS_MASTER);
        assert!(!request_d3hot(&dev, pm));
        assert_eq!(dev.read32(0x44), 0x1234_8508);
        dev.write16(PCI_COMMAND, 0);
        assert!(request_d3hot(&dev, pm));
        assert_eq!(dev.read32(0x44), 0x1234_050B);
        assert_eq!(power_state(&dev, pm), 3);
    }

    #[test]
    fn ecam_offset_bar64_and_msix_rebar_cap_walk() {
        assert_eq!(ecam_offset(0, 0, 1, 0), 0x8000, "device 1 is 32 KiB in");
        assert_eq!(ecam_offset(0, 1, 0, 0), 1 << 20, "a bus is 1 MiB");
        assert_eq!(ecam_offset(0, 3, 31, 7), (3 << 20) | (31 << 15) | (7 << 12));
        assert_eq!(ecam_offset(2, 3, 0, 0), 1 << 20, "a window starting at bus 2 counts from it");

        let dev = device();
        let d = describe(&dev, PciAddr::new(0, 0, 1, 0));
        assert_eq!((d.vendor_id, d.device_id, d.class, d.subclass, d.rev_id), (PCI_VENDOR_NVIDIA, 0x2B85, PCI_CLASS_DISPLAY, 0, 0xA1));
        assert_eq!((d.irq_line, d.irq_pin), (0x0B, 1));
        assert_eq!(d.bars[0], PciBar { phys: 0xC000_0000, size: 16 << 20, flags: 0, _pad: 0 }, "32-bit BAR0");
        assert_eq!(d.bars[1], PciBar { phys: 0x1_E200_0000, size: 16 << 20, flags: PCI_BAR_64BIT | PCI_BAR_PREFETCH, _pad: 0 }, "64-bit BAR1 takes slots 1 and 2");
        assert_eq!(d.bars[2], PciBar::default(), "the upper half's slot stays empty");
        assert_eq!(d.bars[3], PciBar { phys: 0xC100_0000, size: 1 << 20, flags: PCI_BAR_64BIT, _pad: 0 }, "64-bit BAR3");
        assert_eq!((d.bars[5].phys, d.bars[5].size, d.bars[5].flags), (0xE000, 128, PCI_BAR_IO), "I/O BAR5");
        assert_eq!(dev.read32(PCI_BAR0 + 4), 0xE200_000C, "sizing restored the BAR");
        assert_eq!((d.msi_cap, d.msix_cap), (0x40, 0x80), "the walk finds MSI and MSI-X");
        assert_eq!((d.msix_table_size, d.msix_table_bir, d.msix_table_offset), (4, 0, 0xF0_0000));
        assert_eq!((d.msix_pba_bir, d.msix_pba_offset), (0, 0xF0_1000));
        assert_eq!(d.rebar_cap, 0x200, "the extended walk finds Resizable BAR");
        assert_eq!(find_cap(&dev, PCI_CAP_ID_EXP), 0x60);

        // A capability list that points back at itself ends the walk; so does an extended list
        // that links backwards.
        dev.write32(0x80, 0x0003_4011); // MSI-X now links back to MSI
        assert_eq!(find_cap(&dev, 0x09), 0, "a looping list is not followed forever");
        dev.write32(0x200, 0x1001_0007);
        assert_eq!(find_ext_cap(&dev, 0x0042), 0, "a backward extended link ends the walk");

        // The PAL v4 record is ABI.
        assert_eq!(core::mem::size_of::<PciDeviceDesc>(), 184);
        assert_eq!(core::mem::offset_of!(PciDeviceDesc, bars), 40);

        // The header type is the byte at 0x0E, whatever the cache line size beside it says: a
        // bridge's BARs are left alone, and a device with a cache line size set is still sized.
        let dev = device();
        dev.write32(0x0C, 0x0000_0010); // cache line size 16 dwords, header type 0
        assert_eq!(describe(&dev, PciAddr::new(0, 0, 1, 0)).bars[0].size, 16 << 20, "a cache line size does not hide the BARs");
        dev.write32(0x0C, 0x0001_0000); // a bridge
        assert_eq!(describe(&dev, PciAddr::new(0, 0, 1, 0)).bars, [PciBar::default(); PCI_MAX_BARS], "a bridge's BARs are not sized");
        assert_eq!(dev.read32(PCI_BAR0), 0xC000_0000, "nor written");
    }

    /// One function of a fake machine.
    fn function(vendor_device: u32, class: u32, header_type: u8) -> Fake {
        let mut s = [0u32; 1024];
        s[0] = vendor_device;
        s[2] = class;
        s[3] = u32::from(header_type) << 16;
        Fake { space: RefCell::new(s), bar_masks: [0; 6] }
    }

    /// A bridge from `primary` to `secondary..=subordinate` with a memory window and a 64-bit
    /// prefetchable one, both `[base, end)` in MiB (base == end: closed).
    fn bridge(primary: u8, secondary: u8, subordinate: u8, mem: (u32, u32), pref: (u64, u64)) -> Fake {
        let f = function(0x0001_1D6B, 0x0604_0000, 1);
        let mut s = f.space.borrow_mut();
        s[0x18 / 4] = u32::from(primary) | u32::from(secondary) << 8 | u32::from(subordinate) << 16;
        let closed = 0x0000_FFF0; // base above limit
        s[0x20 / 4] = if mem.0 == mem.1 { closed } else { (mem.0 << 4) | ((mem.1 - 1) << 4) << 16 };
        s[0x24 / 4] = if pref.0 == pref.1 { closed } else { (pref.0 as u32 & 0xFFF) << 4 | 1 | ((((pref.1 - 1) as u32 & 0xFFF) << 4) | 1) << 16 };
        s[0x28 / 4] = (pref.0 >> 12) as u32;
        s[0x2C / 4] = (pref.1.saturating_sub(1) >> 12) as u32;
        drop(s);
        f
    }

    /// The machine of the plan's shape, three bridge levels deep:
    /// bus 0: a host bridge, a multi-function device (functions 0 and 3), a root port to bus 1;
    /// bus 1: a switch's upstream port to bus 2..=4; bus 2: two downstream ports (to 3 and 4)
    /// and a port whose bus numbers were never set; bus 3: an SSD with a 64-bit BAR above
    /// 4 GiB; bus 4: a NIC whose BAR lies outside its port's window, and one with no address.
    fn machine() -> std::vec::Vec<((u8, u8, u8), Fake)> {
        let endpoint = |id: u32, class: u32, bar0: u32, bar1: u32, mask: u32| {
            let mut f = function(id, class, 0);
            f.bar_masks = [mask, if bar0 & 4 != 0 { 0xFFFF_FFFF } else { 0 }, 0, 0, 0, 0];
            f.space.borrow_mut()[4] = bar0;
            f.space.borrow_mut()[5] = bar1;
            f
        };
        std::vec![
            ((0, 0, 0), function(0x0000_1D6B, 0x0600_0000, 0)),
            ((0, 2, 0), function(0x0010_1D6B, 0x0C03_3000, 0x80)),
            ((0, 2, 3), function(0x0013_1D6B, 0x0C03_3000, 0x80)),
            ((0, 3, 0), bridge(0, 1, 4, (0xD00, 0xD40), (0x1_0000, 0x1_0100))),
            ((1, 0, 0), bridge(1, 2, 4, (0xD00, 0xD40), (0x1_0000, 0x1_0100))),
            ((2, 0, 0), bridge(2, 3, 3, (0xD00, 0xD00), (0x1_0000, 0x1_0100))),
            ((2, 1, 0), bridge(2, 4, 4, (0xD00, 0xD20), (0, 0))),
            ((2, 2, 0), bridge(0, 0, 0, (0, 0), (0, 0))),
            ((2, 3, 0), bridge(2, 2, 2, (0, 0), (0, 0))), // points back at its own bus
            ((3, 0, 0), endpoint(0x0020_1D6B, 0x0108_0200, 0x0000_0004, 0x0000_0010, 0xFFFF_C004)),
            ((4, 0, 0), endpoint(0x0030_1D6B, 0x0200_0000, 0xD800_0000, 0, 0xFFFF_0000)),
            ((4, 1, 0), endpoint(0x0031_1D6B, 0x0200_0000, 0x0000_0000, 0, 0xFFFF_0000)),
            ((9, 0, 0), function(0x0099_1D6B, 0x0200_0000, 0)), // on a bus no bridge leads to
        ]
    }

    #[test]
    fn pci_bridge_walk_parent_windows_bar64_and_power_on() {
        let machine = machine();
        let absent = function(0xFFFF_FFFF, 0, 0);
        let cfg_of = |bus: u8, dev: u8, func: u8| -> Option<&Fake> { Some(machine.iter().find(|(at, _)| *at == (bus, dev, func)).map_or(&absent, |(_, f)| f)) };
        // The handle of a function is its index; the walk gives each one its bridge's.
        let mut found: std::vec::Vec<(PciAddr, Option<usize>, PciDeviceDesc, Option<PciBridge>)> = std::vec::Vec::new();
        let seen = walk_buses(0, 0xFF, cfg_of, |addr, cfg, parent| {
            found.push((addr, parent, describe(cfg, addr), read_bridge(cfg)));
            found.len() - 1
        });
        let addrs: std::vec::Vec<(u8, u8, u8)> = found.iter().map(|f| (f.0.bus, f.0.dev, f.0.func)).collect();
        let at = |bus: u8, dev: u8, func: u8| addrs.iter().position(|&a| a == (bus, dev, func));
        assert_eq!((seen, found.len()), (12, 12), "every function a bridge leads to, once");
        assert!(at(9, 0, 0).is_none(), "a bus no bridge leads to is never probed");
        assert!(at(0, 2, 3).is_some(), "a multi-function device shows its later functions");
        let order: std::vec::Vec<u8> = found.iter().map(|f| f.0.bus).collect();
        assert!(order.windows(2).all(|w| w[0] <= w[1]), "a bridge comes before what is behind it: {order:?}");
        for (child, parent) in [((0, 3, 0), None), ((1, 0, 0), Some((0, 3, 0))), ((2, 1, 0), Some((1, 0, 0))), ((3, 0, 0), Some((2, 0, 0))), ((4, 1, 0), Some((2, 1, 0)))] {
            let want = parent.map(|(b, d, f)| at(b, d, f).expect("the bridge was found"));
            assert_eq!(found[at(child.0, child.1, child.2).unwrap()].1, want, "the bridge above {child:?}");
        }
        let port = found[at(2, 0, 0).unwrap()].3.expect("a type 1 header is a bridge");
        assert_eq!((port.secondary, port.subordinate), (3, 3));
        assert_eq!(port.mem, PciWindow::CLOSED, "base above limit is a closed window");
        assert_eq!(port.pref, PciWindow { base: 0x1_0000 << 20, end: 0x1_0100 << 20 }, "a 64-bit prefetchable window above 4 GiB");
        assert_eq!(found[at(2, 1, 0).unwrap()].3.unwrap().mem, PciWindow { base: 0xD00 << 20, end: 0xD20 << 20 });
        assert_eq!(found[at(0, 0, 0).unwrap()].3, None, "a type 0 header is no bridge");
        assert_eq!(found[at(1, 0, 0).unwrap()].2.bars, [PciBar::default(); PCI_MAX_BARS], "a bridge's BARs are left alone");

        // BARs against the windows of the bridge above: the SSD's 64-bit BAR above 4 GiB is
        // inside its port's prefetchable window; one NIC's lies outside its port's window and
        // the other's has no address.
        let mut flags = |bus, dev| {
            let i = at(bus, dev, 0).unwrap();
            let parent = found[i].1.and_then(|p| found[p].3);
            let flagged = mark_unassigned_bars(&mut found[i].2, parent.as_ref());
            (found[i].2.bars[0], flagged)
        };
        let (ssd, flagged) = flags(3, 0);
        assert_eq!((ssd.phys, ssd.size, ssd.flags, flagged), (0x10_0000_0000, 0x4000, PCI_BAR_64BIT, 0), "a 64-bit BAR above 4 GiB is kept whole and reachable");
        let (outside, flagged) = flags(4, 0);
        assert_eq!((outside.phys, outside.flags & PCI_BAR_UNASSIGNED, flagged), (0xD800_0000, PCI_BAR_UNASSIGNED, 1), "a BAR outside its bridge's windows is flagged");
        let (zero, flagged) = flags(4, 1);
        assert_eq!((zero.phys, zero.size, zero.flags & PCI_BAR_UNASSIGNED, flagged), (0, 0x1_0000, PCI_BAR_UNASSIGNED, 1), "a BAR at address 0 is flagged");
        let mut root = PciDeviceDesc::default();
        root.bars[0] = PciBar { phys: 0xC000_0000, size: 0x1000, flags: 0, _pad: 0 };
        root.bars[1] = PciBar { phys: 0xE000, size: 0x80, flags: PCI_BAR_IO, _pad: 0 };
        root.bars[2] = PciBar { phys: 0, size: 0x100, flags: PCI_BAR_IO, _pad: 0 };
        assert_eq!(mark_unassigned_bars(&mut root, None), 0, "on the root bus any address but 0 stands, and I/O BARs are not judged");
        assert!(!PciWindow { base: 0x1000, end: 0x2000 }.holds(0x1800, 0x1000) && PciWindow { base: 0x1000, end: 0x2000 }.holds(0x1000, 0x1000) && !PciWindow::CLOSED.holds(0, 0));
        assert_eq!(walk_buses(1, 0xFF, cfg_of, |_, _, _: Option<()>| ()), 8, "a walk from another root sees what is behind it");
        assert_eq!(walk_buses(0, 2, cfg_of, |_, _, _: Option<()>| ()), 9, "and never leaves the ECAM window's buses");
        assert_eq!(walk_buses(0, 0xFF, |_, _, _| None::<&Fake>, |_, _, _: Option<()>| ()), 0, "a machine with no ECAM for a bus has no functions there");

        // Power: a function in D3hot loses its BARs and command register on the way to D0
        // unless it says otherwise; what was there is put back.
        let dev = device();
        dev.write32(0x40, 0x0003_6001); // the first capability is power management now
        dev.write32(0x04, 0x0010_0006); // memory decoding and bus mastering on
        assert_eq!((power_state(&dev, 0x40), power_state(&dev, 0)), (0, 0), "D0, and always D0 without the capability");
        assert_eq!(begin_power_on(&dev, 0x40), None, "a function in D0 is left alone");
        dev.write32(0x44, 0x0000_8003); // D3hot, with a wake event pending
        let before: std::vec::Vec<u32> = (0..6).map(|i| dev.read32(PCI_BAR0 + 4 * i)).collect();
        let saved = begin_power_on(&dev, 0x40).expect("a function in D3hot is woken");
        assert_eq!(dev.read32(0x44) & 3, 0, "the state field is D0");
        // The soft reset a real function does here: BARs, command and interrupt line cleared.
        for reg in [0x04u16, 0x0C, 0x3C] {
            dev.write32(reg, 0);
        }
        for i in 0..6 {
            dev.space.borrow_mut()[4 + i] = 0;
        }
        assert!(finish_power_on(&dev, 0x40, &saved), "the function reports D0");
        let after: std::vec::Vec<u32> = (0..6).map(|i| dev.read32(PCI_BAR0 + 4 * i)).collect();
        assert_eq!(after, before, "every BAR is back");
        assert_eq!((dev.read16(PCI_COMMAND), dev.read8(PCI_INTERRUPT_LINE)), (0x0006, 0x0B), "and so are the command register and the interrupt line");
        dev.write32(0x44, 0x0000_0003);
        assert!(!finish_power_on(&dev, 0x40, &saved), "a function still in D3hot is reported, not written");
    }
}
