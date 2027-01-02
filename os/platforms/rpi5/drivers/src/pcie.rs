//! BCM2712 brcmstb, docs/hw-specs/rpi5-bcm2712-soc.md §4.5 and
//! docs/hw-specs/rpi5-rp1-io.md §§1–2. All register offsets are RC-relative.

use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::hal::HalError;
use makepad_os_core::pci::{self, ConfigAccess};
use crate::{dsb, rp1, wait_ns};

pub const RP1_INBOUND_DMA_OFFSET: u64 = 0x10_0000_0000;
pub const RP1_DMA: Window = Window { cpu: 0, bus: RP1_INBOUND_DMA_OFFSET, len: 1 << 36 };

/// PCIe2 address of a byte in BCM2712 RAM. No raw-address constructor.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rp1DmaAddr(u64);

impl Rp1DmaAddr {
    pub const fn from_cpu(pa: u64) -> Option<Self> {
        if pa < RP1_DMA.len { Some(Self(RP1_INBOUND_DMA_OFFSET + pa)) } else { None }
    }

    pub const fn checked_add(self, bytes: u64) -> Option<Self> {
        match self.0.checked_add(bytes) {
            Some(end) if end < RP1_DMA.bus + RP1_DMA.len => Some(Self(end)),
            _ => None,
        }
    }

    pub const fn get(self) -> u64 { self.0 }
}

impl From<Rp1DmaAddr> for u64 {
    fn from(addr: Rp1DmaAddr) -> Self { addr.get() }
}

/// For known in-aperture constants. Panics outside the window. For dynamic
/// addresses, use the fallible Rp1DmaAddr::from_cpu instead.
pub const fn cpu_pa_to_rp1_dma(pa: u64) -> u64 {
    match Rp1DmaAddr::from_cpu(pa) {
        Some(addr) => addr.get(),
        None => panic!("physical address outside RP1 DMA aperture"),
    }
}

pub const fn rp1_dma_to_cpu_pa(dma: u64) -> Option<u64> {
    let pa = dma.wrapping_sub(RP1_INBOUND_DMA_OFFSET);
    if pa < RP1_DMA.len { Some(pa) } else { None }
}

/// One DTB ranges or dma-ranges entry, or a BAR mapped through such an entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Window {
    pub cpu: u64,
    pub bus: u64,
    pub len: u64,
}

impl Window {
    fn valid(self) -> bool {
        self.len != 0 && self.cpu.checked_add(self.len).is_some_and(|end| end <= 1 << 40)
            && self.bus.checked_add(self.len).is_some()
    }

    pub fn cpu_to_bus(self, pa: u64, bytes: u64) -> Option<u64> {
        let offset = pa.checked_sub(self.cpu)?;
        (self.valid() && bytes != 0 && offset.checked_add(bytes)? <= self.len).then(|| self.bus + offset)
    }

    pub fn bus_to_cpu(self, bus: u64, bytes: u64) -> Option<u64> {
        let offset = bus.checked_sub(self.bus)?;
        (self.valid() && bytes != 0 && offset.checked_add(bytes)? <= self.len).then(|| self.cpu + offset)
    }

    /// The memory windows of a PCI host's `ranges` or `dma-ranges` below a bus with two address
    /// cells: three child cells (the first says which space), two parent and two size cells.
    pub fn from_dtb(value: &[u8]) -> impl Iterator<Item = Self> + '_ {
        const CELLS: usize = 7;
        const MEMORY: u32 = 2 << 24;
        let whole = if value.len() % (4 * CELLS) == 0 { value } else { &[] };
        whole.chunks_exact(4 * CELLS).filter_map(|entry| {
            let cell = |i: usize| u32::from_be_bytes([entry[4 * i], entry[4 * i + 1], entry[4 * i + 2], entry[4 * i + 3]]);
            let wide = |i| u64::from(cell(i)) << 32 | u64::from(cell(i + 1));
            let window = Self { bus: wide(1), cpu: wide(3), len: wide(5) };
            (cell(0) & MEMORY != 0 && window.valid()).then_some(window)
        })
    }

    pub(crate) fn bar(ranges: &[Self], bus: u64, len: u64) -> Result<Self, HalError> {
        if !len.is_power_of_two() || bus & (len - 1) != 0 {
            return Err(HalError::UnalignedAddress);
        }
        let cpu = ranges.iter().find_map(|r| r.bus_to_cpu(bus, len)).ok_or(HalError::NotMapped)?;
        Ok(Self { cpu, bus, len })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Port {
    Pcie1,
    Pcie2,
}

impl Port {
    pub const fn base(self) -> u64 {
        match self {
            Self::Pcie1 => 0x10_0011_0000,
            Self::Pcie2 => 0x10_0012_0000,
        }
    }
}

pub const RC_LEN: u32 = 0x9310;
const STATUS: u32 = 0x4068;
const EXT_CFG_DATA: u32 = 0x8000;
const EXT_CFG_INDEX: u32 = 0x9000;
const BAR2: u32 = 0x4034;
const REMAP: u32 = 0x40ac;
const MIB: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rp1Bars {
    pub bar0: Window,
    pub bar1: Window,
    pub bar2: Window,
}

/// [PROVISIONAL] Require the board to confirm the register and polarity.
/// The candidate offsets in §4.5.1 include an alternate MSI register.
/// No default reset recipe is safe across all EEPROM and SoC revisions.
#[derive(Clone, Copy, Debug)]
pub struct Perst {
    pub offset: u32,
    pub bit: u8,
    pub release_high: bool,
}

/// [PROVISIONAL] The board supplies the two independently encoded size fields
/// and an outbound range reserved for this endpoint. Refclk must be running.
#[derive(Clone, Copy, Debug)]
pub struct ColdLink {
    pub perst: Perst,
    pub bar2_size_code: u8,
    pub scb0_size_code: u8,
    pub outbound: Window,
    pub timeout_ns: u64,
}

/// One exclusive owner of a mapped root port. Config borrows it for the
/// complete sequence of indexed accesses, including read/modify/write.
pub struct RootPort<M> {
    port: Port,
    io: M,
}

impl<M: Mmio> RootPort<M> {
    pub fn new(port: Port, io: M) -> Self { Self { port, io } }

    pub fn link_up(&self) -> bool {
        let status = self.io.r32(STATUS);
        status != u32::MAX && status & 0x30 == 0x30
    }

    /// The two point-to-point links have no downstream switch.
    pub fn config(&mut self, bus: u8, dev: u8, func: u8) -> Result<Config<'_, M>, HalError> {
        if dev != 0 || bus > 1 || func >= pci::PCI_FUNCTIONS || (bus == 0 && func != 0) {
            return Err(HalError::InvalidArg);
        }
        let index = pci::ecam_offset(0, bus, dev, func) as u32;
        Ok(Config { root: self, index })
    }

    /// Cross-check both halves of the live inbound mapping before enabling DMA.
    /// The DTB supplies the length. The BAR2 size encoding is [PROVISIONAL],
    /// so return the observed code for comparison with the board's telemetry.
    pub fn verify_inbound(&self, dt: Window) -> Result<u8, HalError> {
        let base = self.io.r64(BAR2);
        let target = self.io.r64(REMAP);
        let code = (base & 31) as u8;
        if !dt.valid() || dt.len < 4096 || code == 0 || target & 1 == 0 || base & !0xfff != dt.bus
            || target & !0xfff != dt.cpu
        {
            return Err(HalError::NotMapped);
        }
        Ok(code)
    }

    pub(crate) fn rp1_config(&mut self) -> Result<Config<'_, M>, HalError> {
        if self.port != Port::Pcie2 {
            return Err(HalError::InvalidArg);
        }
        let cfg = self.config(1, 0, 0)?;
        if cfg.try_read32(pci::PCI_VENDOR_ID)? != 0x0001_1de4 {
            return Err(HalError::NotFound);
        }
        Ok(cfg)
    }

    /// Preserve the live EEPROM link and BAR assignments. A sizing write on
    /// PCIe2 could interrupt running peripherals. BAR0/2 lengths [PROVISIONAL].
    pub fn probe_rp1(&mut self, ranges: &[Window], dma: Window) -> Result<Rp1Bars, HalError> {
        if dma != RP1_DMA {
            return Err(HalError::NotMapped);
        }
        self.verify_inbound(dma)?;
        let cfg = self.rp1_config()?;
        let read_bar = |reg, len| {
            let low = cfg.try_read32(reg)?;
            if low & 7 != 0 && !(reg == 0x18 && low & 7 == 4) {
                return Err(HalError::Unsupported);
            }
            let high = if low & 4 != 0 { cfg.try_read32(reg + 4)? } else { 0 };
            Window::bar(ranges, (u64::from(high) << 32) | u64::from(low & !15), len)
        };
        let bar0 = read_bar(0x10, 0x4000)?;
        let bar1 = read_bar(0x14, u64::from(rp1::BAR1_LEN))?;
        let bar2 = read_bar(0x18, 0x1_0000)?;
        let overlaps = |a: Window, b: Window| a.cpu < b.cpu + b.len && b.cpu < a.cpu + a.len;
        if overlaps(bar0, bar1) || overlaps(bar1, bar2) || overlaps(bar0, bar2) {
            return Err(HalError::Corrupt);
        }
        if !pci::enable_traffic(&cfg, true, true) {
            return Err(HalError::Io);
        }
        Ok(Rp1Bars { bar0, bar1, bar2 })
    }

    /// Returns true only if this call trained PCIe1. A warm link keeps all
    /// firmware windows. PCIe2 can never reach the reset or window writes.
    pub fn prepare_external(&mut self, dma: Window, cold: Option<ColdLink>, clock: &impl Clock) -> Result<bool, HalError> {
        if self.port != Port::Pcie1 {
            return Err(HalError::InvalidArg);
        }
        if self.link_up() {
            self.verify_inbound(dma)?;
            return Ok(false);
        }
        let c = cold.ok_or(HalError::NotFound)?;
        let out = c.outbound;
        let reset = c.perst;
        if self.io.r32(STATUS) == u32::MAX || !out.valid() || !dma.valid()
            || (out.cpu | out.bus | out.len) & (MIB - 1) != 0
            || (dma.cpu | dma.bus) & 0xfff != 0 || dma.len < 4096 || !dma.len.is_power_of_two()
            || !(1..=31).contains(&c.bar2_size_code) || c.scb0_size_code > 31
            || reset.bit >= 32 || !matches!(reset.offset, 0x9210 | 0x4060 | 0x4064)
        {
            return Err(HalError::InvalidArg);
        }
        let limit = out.cpu + out.len - 1;
        let bus_limit = out.bus + out.len - 1;
        if out.bus <= u32::MAX as u64 && bus_limit > u32::MAX as u64 {
            return Err(HalError::InvalidArg);
        }
        wait_ns(clock, 100_000_000);
        let old = self.io.r32(reset.offset);
        if old == u32::MAX {
            return Err(HalError::Io);
        }
        let mask = 1 << reset.bit;
        self.io.w32(reset.offset, if reset.release_high { old | mask } else { old & !mask });
        dsb();
        let start = clock.now_ns();
        while !self.link_up() {
            let elapsed = clock.now_ns().wrapping_sub(start);
            if elapsed >= c.timeout_ns {
                return Err(HalError::Io);
            }
            clock.wait((c.timeout_ns - elapsed).min(1_000_000));
        }

        self.program_windows(c, dma, limit, bus_limit)?;
        Ok(true)
    }

    fn program_windows(&mut self, c: ColdLink, dma: Window, limit: u64, bus_limit: u64) -> Result<(), HalError> {
        let out = c.outbound;
        let m = &self.io;
        // WIN0 maps CPU base..=limit to the PCI bus target.
        let base_limit = |base: u64, end: u64| ((base >> 16) as u32 & 0xfff0) | (end as u32 & 0xfff0_0000);
        m.w64(0x400c, out.bus);
        m.w32(0x4080, (out.cpu >> 32) as u32);
        m.w32(0x4084, (limit >> 32) as u32);
        m.w32(0x4070, base_limit(out.cpu, limit));
        m.w64(BAR2, dma.bus | u64::from(c.bar2_size_code));
        m.w32(REMAP + 4, (dma.cpu >> 32) as u32);
        m.w32(REMAP, dma.cpu as u32 | 1);
        let ctrl = (m.r32(0x4008) & !(31 << 27)) | (u32::from(c.scb0_size_code) << 27);
        m.w32(0x4008, ctrl | (1 << 12) | (1 << 13));
        dsb();
        if self.verify_inbound(dma)? != c.bar2_size_code || m.r64(0x400c) != out.bus
            || m.r32(0x4080) & 0xff != (out.cpu >> 32) as u32 || m.r32(0x4084) & 0xff != (limit >> 32) as u32
            || m.r32(0x4070) & 0xfff0_fff0 != base_limit(out.cpu, limit)
        {
            return Err(HalError::Io);
        }

        let root = self.config(0, 0, 0)?;
        root.write32(pci::PCI_BRIDGE_BUSES, (root.read32(pci::PCI_BRIDGE_BUSES) & 0xff00_0000) | 0x0001_0100);
        let bridge = base_limit(out.bus, bus_limit);
        if bus_limit <= u32::MAX as u64 {
            root.write32(pci::PCI_BRIDGE_MEM_WINDOW, bridge);
        } else {
            root.write32(pci::PCI_BRIDGE_PREF_BASE_HI, (out.bus >> 32) as u32);
            root.write32(pci::PCI_BRIDGE_PREF_LIMIT_HI, (bus_limit >> 32) as u32);
            root.write32(pci::PCI_BRIDGE_PREF_WINDOW, bridge | 0x0001_0001);
        }
        if root.read32(pci::PCI_BRIDGE_BUSES) & 0xff_ffff != 0x0001_0100 || !pci::enable_traffic(&root, true, true) {
            return Err(HalError::Io);
        }
        Ok(())
    }
}

pub struct Config<'a, M> {
    root: &'a mut RootPort<M>,
    index: u32,
}

impl<M: Mmio> Config<'_, M> {
    fn select(&self, reg: u16) -> Result<u32, HalError> {
        if reg >= pci::PCI_CONFIG_SPACE_LEN || reg & 3 != 0 {
            return Err(HalError::InvalidArg);
        }
        if self.index == 0 {
            return Ok(u32::from(reg));
        }
        if !self.root.link_up() {
            return Err(HalError::NotFound);
        }
        self.root.io.w32(EXT_CFG_INDEX, self.index);
        dsb();
        Ok(EXT_CFG_DATA + u32::from(reg))
    }

    pub fn try_read32(&self, reg: u16) -> Result<u32, HalError> {
        Ok(self.root.io.r32(self.select(reg)?))
    }

    pub fn try_write32(&self, reg: u16, value: u32) -> Result<(), HalError> {
        self.root.io.w32(self.select(reg)?, value);
        dsb();
        Ok(())
    }
}

impl<M: Mmio> ConfigAccess for Config<'_, M> {
    fn read32(&self, reg: u16) -> u32 {
        self.try_read32(reg).unwrap_or(u32::MAX)
    }

    fn write32(&self, reg: u16, value: u32) {
        let _ = self.try_write32(reg, value);
    }

    fn write16(&self, reg: u16, value: u16) {
        if reg & 1 != 0 {
            return;
        }
        if reg == pci::PCI_COMMAND {
            // Status in the high half has write-one-to-clear bits.
            self.write32(reg, u32::from(value));
        } else if let Ok(old) = self.try_read32(reg & !3) {
            let shift = (reg & 2) * 8;
            self.write32(reg & !3, (old & !(0xffff << shift)) | (u32::from(value) << shift));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{Regs, Timer};
    use std::vec::Vec;

    #[test]
    fn dma_round_trip_and_aperture_limits() {
        assert_eq!(cpu_pa_to_rp1_dma(0x0123_4000), 0x10_0123_4000);
        for pa in [0, 0x0123_4000, 1 << 32, (1 << 36) - 1] {
            let addr = Rp1DmaAddr::from_cpu(pa).unwrap();
            assert_eq!(addr.get(), (1 << 36) + pa);
            assert_eq!(rp1_dma_to_cpu_pa(addr.get()), Some(pa));
            assert_eq!(addr.checked_add(u64::MAX), None);
            assert_eq!(addr.checked_add((1 << 36) - pa), None);
        }
        for pa in [1 << 36, 1 << 37, u64::MAX] {
            assert_eq!(Rp1DmaAddr::from_cpu(pa), None);
        }
        for bus in [0, (1 << 36) - 1, 1 << 37, u64::MAX] {
            assert_eq!(rp1_dma_to_cpu_pa(bus), None);
        }
        let broken = Window { cpu: 0, bus: u64::MAX - 1, len: 4096 };
        assert_eq!(broken.cpu_to_bus(0, 1), None);
        assert_eq!(broken.bus_to_cpu(u64::MAX, 1), None);
    }

    #[test]
    fn dtb_windows_keep_memory_entries_only() {
        let bytes = |cells: &[u32]| cells.iter().flat_map(|c| c.to_be_bytes()).collect::<Vec<_>>();
        let outbound = [0x0200_0000, 0, 0, 0x1f, 0, 0, 0xffff_fffc];
        let wide = [0x4300_0000, 4, 0, 0x1c, 0, 3, 0];
        let io = [0x0100_0000, 0, 0, 0x1f, 0, 0, 0x1_0000];
        let empty = [0x0200_0000, 0, 0, 0x1f, 0, 0, 0];
        let all = bytes(&[outbound, wide, io, empty].concat());
        assert_eq!(Window::from_dtb(&all).collect::<Vec<_>>(), [
            Window { cpu: 0x1f_0000_0000, bus: 0, len: 0xffff_fffc },
            Window { cpu: 0x1c_0000_0000, bus: 0x4_0000_0000, len: 0x3_0000_0000 },
        ]);
        let inbound = bytes(&[0x0200_0000, 0x10, 0, 0, 0, 0x10, 0]);
        assert_eq!(Window::from_dtb(&inbound).next(), Some(RP1_DMA));
        assert_eq!(Window::from_dtb(&all[..all.len() - 4]).count(), 0);
    }

    #[test]
    fn indexed_config_guards_bdf_alignment_and_link_on_each_transaction() {
        let regs = Regs::default();
        let mut rc = RootPort::new(Port::Pcie1, &regs);
        for (bus, dev, func) in [(0, 1, 0), (0, 0, 1), (1, 1, 0), (1, 32, 0), (1, 0, 8), (2, 0, 0)] {
            assert!(rc.config(bus, dev, func).is_err());
        }
        let root = rc.config(0, 0, 0).unwrap();
        root.try_write32(0x18, 0x0001_0100).unwrap();
        assert_eq!(root.try_read32(0x18), Ok(0x0001_0100));
        let cfg = rc.config(1, 0, 7).unwrap();
        for status in [0, 0x10, 0x20, u32::MAX] {
            regs.set(STATUS, status);
            assert_eq!(cfg.try_read32(0), Err(HalError::NotFound));
            assert_eq!(cfg.try_write32(4, 6), Err(HalError::NotFound));
        }
        regs.set(STATUS, 0x30);
        assert_eq!(cfg.try_read32(2), Err(HalError::InvalidArg));
        assert_eq!(cfg.try_write32(4096, 0), Err(HalError::InvalidArg));
        cfg.try_write32(0xffc, 123).unwrap();
        assert_eq!(cfg.try_read32(0xffc), Ok(123));
        regs.set(STATUS, 0);
        assert_eq!(cfg.read32(0), u32::MAX);
        assert_eq!(&*regs.writes.borrow(), &[
            (0x18, 0x0001_0100), (0x9000, 0x107000), (0x8ffc, 123), (0x9000, 0x107000),
        ]);
    }

    #[test]
    fn eeprom_bars_preserve_zero_based_bus_mapping_and_live_link() {
        let regs = Regs::default();
        let mut rc = RootPort::new(Port::Pcie2, &regs);
        let ranges = [Window { cpu: 0x1f_0000_0000, bus: 0, len: 0xffff_fffc }];
        regs.set(STATUS, 0xb0);
        regs.set(BAR2, 31);
        regs.set(BAR2 + 4, 16);
        regs.set(REMAP, 1);
        regs.set(0x8000, 0x0001_1de4);
        regs.set(0x8004, 0xff00_0001);
        regs.set(0x8010, 0x40_0000);
        regs.set(0x8014, 0);
        regs.set(0x8018, 0x41_0000);
        let bars = rc.probe_rp1(&ranges, RP1_DMA).unwrap();
        assert_eq!(bars.bar0.cpu, 0x1f_0040_0000);
        assert_eq!(bars.bar1.cpu, 0x1f_0000_0000);
        assert_eq!(bars.bar2.cpu, 0x1f_0041_0000);
        assert_eq!(regs.r32(0x8004), 7);
        assert!(regs.writes.borrow().iter().all(|&pair| matches!(pair, (0x9000, 0x100000) | (0x8004, 7))));
        regs.writes.borrow_mut().clear();
        assert_eq!(rc.prepare_external(RP1_DMA, None, &Timer::default()), Err(HalError::InvalidArg));
        regs.set(REMAP, 0);
        assert_eq!(rc.probe_rp1(&ranges, RP1_DMA), Err(HalError::NotMapped));
        regs.set(REMAP, 1);
        regs.set(BAR2 + 4, 0);
        assert_eq!(rc.probe_rp1(&ranges, RP1_DMA), Err(HalError::NotMapped));
        regs.set(BAR2 + 4, 16);
        assert!(regs.writes.borrow().is_empty());
        regs.set(0x8018, 0);
        assert_eq!(rc.probe_rp1(&ranges, RP1_DMA), Err(HalError::Corrupt));
        regs.set(0x8000, 0xffff_ffff);
        assert_eq!(rc.probe_rp1(&ranges, RP1_DMA), Err(HalError::NotFound));
        regs.set(STATUS, 0x10);
        assert_eq!(rc.probe_rp1(&ranges, RP1_DMA), Err(HalError::NotFound));
        assert!(regs.writes.borrow().iter().all(|&(off, _)| off == 0x9000));
    }
}
