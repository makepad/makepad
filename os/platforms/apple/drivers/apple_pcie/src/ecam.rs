//! Configuration access and outbound address space of the Apple PCIe root complex.
//!
//! The Apple ECAM window only takes 32-bit aligned accesses, and a config read of a bus whose
//! link is down (or of a device slot no root port answers) aborts on the fabric instead of
//! returning all ones. [`AppleEcam`] therefore issues only aligned 32-bit accesses, answers
//! `u32::MAX` itself for a function the root complex says is not there, and makes 16-bit writes
//! safe for the dwords whose upper half holds write-one-to-clear status bits.

use makepad_os_core::drv::Mmio;
use makepad_os_core::hal::HalError;
use makepad_os_core::pci::{ecam_offset, find_cap, ConfigAccess, PciAddr, PCI_CAP_ID_EXP, PCI_COMMAND, PCI_HEADER_KIND_BRIDGE, PCI_HEADER_KIND_MASK, PCI_HEADER_TYPE};

use crate::regs::{BAR_MIN_ALIGN, BRIDGE_WINDOW_ALIGN};

/// The dword of a type 1 header whose upper half is the RW1C Secondary Status register.
const PCI_BRIDGE_IO_AND_SEC_STATUS: u16 = 0x1C;
/// PCI Express capability dwords whose lower half is a control register and whose upper half is
/// a status register with only RO/RW1C bits: Device, Link, Slot and Link 2 Control/Status.
const PCIE_CTL_STS_DWORDS: [u16; 4] = [0x08, 0x10, 0x18, 0x30];

/// `ranges` phys.hi: the address-space code in bits 25:24 and the prefetchable bit 30.
const SPACE_SHIFT: u32 = 24;
const SPACE_MASK: u32 = 3;
const SPACE_MEM32: u32 = 2;
const SPACE_MEM64: u32 = 3;
const PREFETCHABLE: u32 = 1 << 30;
/// One entry: 3 PCI address cells, 2 CPU address cells, 2 size cells.
const RANGE_CELLS: usize = 7;

/// One outbound PCIe memory window parsed from ADT/FDT `ranges`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcieRange {
    pub pci_base: u64,
    pub cpu_base: u64,
    pub size: u64,
    pub is_64bit: bool,
    pub prefetchable: bool,
}

impl PcieRange {
    /// Parses IEEE 1275 7-cell big-endian (FDT) `ranges`. I/O and configuration ranges are
    /// skipped (nothing maps them); returns how many memory windows went to `out`.
    pub fn parse_fdt_ranges(bytes: &[u8], out: &mut [Option<Self>]) -> usize {
        Self::parse(bytes, out, u32::from_be_bytes, false)
    }

    /// The Apple Device Tree layout: little-endian cells, and each two-cell number a
    /// little-endian `u64` (low cell first), as every ADT address and size is stored.
    pub fn parse_adt_ranges(bytes: &[u8], out: &mut [Option<Self>]) -> usize {
        Self::parse(bytes, out, u32::from_le_bytes, true)
    }

    fn parse(bytes: &[u8], out: &mut [Option<Self>], cell: fn([u8; 4]) -> u32, low_first: bool) -> usize {
        let mut n = 0;
        for entry in bytes.chunks_exact(4 * RANGE_CELLS) {
            if n == out.len() {
                break;
            }
            let c = |i: usize| cell([entry[4 * i], entry[4 * i + 1], entry[4 * i + 2], entry[4 * i + 3]]);
            let pair = |i: usize| {
                let (hi, lo) = if low_first { (c(i + 1), c(i)) } else { (c(i), c(i + 1)) };
                u64::from(hi) << 32 | u64::from(lo)
            };
            let flags = c(0);
            let space = (flags >> SPACE_SHIFT) & SPACE_MASK;
            if space != SPACE_MEM32 && space != SPACE_MEM64 {
                continue;
            }
            let range = PcieRange { pci_base: pair(1), cpu_base: pair(3), size: pair(5), is_64bit: space == SPACE_MEM64, prefetchable: flags & PREFETCHABLE != 0 };
            if range.size == 0 || range.pci_base.checked_add(range.size).is_none() || range.cpu_base.checked_add(range.size).is_none() {
                continue;
            }
            out[n] = Some(range);
            n += 1;
        }
        n
    }

    /// The CPU physical address of `len` bytes at PCI bus address `pci_addr`, when the window
    /// holds all of them.
    pub fn pci_to_cpu(&self, pci_addr: u64, len: u64) -> Option<u64> {
        let end = pci_addr.checked_add(len)?;
        (pci_addr >= self.pci_base && end <= self.pci_base + self.size).then(|| self.cpu_base + (pci_addr - self.pci_base))
    }

    fn pci_end(&self) -> u64 {
        self.pci_base + self.size
    }
}

/// Strictly 32-bit aligned Apple ECAM accessor with RW1C protection and link/port gating.
pub struct AppleEcam<'a, M: Mmio> {
    mmio: &'a M,
    ecam_len: u64,
    bus_start: u8,
    bus_end: u8,
    addr: PciAddr,
    /// False when the root complex has no live path to `addr` (no port, link down, or a
    /// device slot other than 0 on a point-to-point link): every access is answered here.
    open: bool,
}

impl<'a, M: Mmio> AppleEcam<'a, M> {
    pub fn new(mmio: &'a M, ecam_len: u64, bus_start: u8, bus_end: u8, addr: PciAddr, open: bool) -> Self {
        Self { mmio, ecam_len, bus_start, bus_end, addr, open }
    }

    pub fn addr(&self) -> PciAddr {
        self.addr
    }

    /// True when accesses reach the hardware.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The register file and where this function's configuration space starts in it, if accesses
    /// reach the hardware.
    pub fn window(&self) -> Option<(&'a M, u32)> {
        self.reg(0).map(|off| (self.mmio, off))
    }

    /// The ECAM register offset of the aligned dword holding `offset`, if it may be accessed.
    fn reg(&self, offset: u16) -> Option<u32> {
        let a = self.addr;
        if !self.open || a.bus < self.bus_start || a.bus > self.bus_end || offset >= 0x1000 {
            return None;
        }
        let off = ecam_offset(self.bus_start, a.bus, a.dev, a.func) + u64::from(offset & 0xFFC);
        (off + 4 <= self.ecam_len && off <= u64::from(u32::MAX - 3)).then_some(off as u32)
    }
}

impl<M: Mmio> ConfigAccess for AppleEcam<'_, M> {
    /// Always issues 32-bit aligned `r32(ecam_off + (offset & 0xFFC))`.
    /// Returns `u32::MAX` if out of bounds.
    fn read32(&self, offset: u16) -> u32 {
        self.reg(offset).map_or(u32::MAX, |r| self.mmio.r32(r))
    }

    /// Always issues 32-bit aligned `w32`.
    fn write32(&self, offset: u16, value: u32) {
        if let Some(r) = self.reg(offset) {
            self.mmio.w32(r, value)
        }
    }

    /// Overrides default `write16` to zero RW1C upper halves at `0x04` (PCI_COMMAND/STATUS),
    /// `0x1E` (Secondary Status) and the PCI Express capability's Device, Link, Slot and Link 2
    /// Status registers, so pending status bits are never spuriously cleared by a control write.
    /// The capability lookup runs only for writes into `0x40..0x100`.
    fn write16(&self, offset: u16, value: u16) {
        let dword = offset & 0xFFC;
        let shift = (offset & 2) * 8;
        let mut other = self.read32(dword) & !(0xFFFF << shift);
        let rw1c_upper = shift == 0
            && (dword == PCI_COMMAND
                || (dword == PCI_BRIDGE_IO_AND_SEC_STATUS && self.read8(PCI_HEADER_TYPE) & PCI_HEADER_KIND_MASK == PCI_HEADER_KIND_BRIDGE)
                || ((0x40..0x100).contains(&dword) && {
                    let exp = u16::from(find_cap(self, PCI_CAP_ID_EXP));
                    exp != 0 && PCIE_CTL_STS_DWORDS.iter().any(|&d| exp + d == dword)
                }));
        if rw1c_upper {
            other &= 0x0000_FFFF;
        }
        self.write32(dword, other | (u32::from(value) << shift));
    }
}

/// Outbound PCIe BAR bump allocator enforcing 16 KiB minimum BAR alignment (page isolation
/// on Apple Silicon) and 1 MiB bridge-window granularity.
pub struct OutboundAllocator {
    mem32: Option<(PcieRange, u64)>,  // (range, cursor)
    pref64: Option<(PcieRange, u64)>, // (range, cursor)
}

impl OutboundAllocator {
    /// Takes the first non-prefetchable window wholly below 4 GiB of bus space as the 32-bit
    /// window (a 32-bit BAR or bridge memory window cannot hold more) and the first prefetchable
    /// 64-bit window as the prefetchable one.
    pub fn new(ranges: &[PcieRange]) -> Self {
        let mem32 = ranges.iter().find(|r| !r.prefetchable && r.pci_end() <= 1 << 32);
        let pref64 = ranges.iter().find(|r| r.prefetchable && r.is_64bit);
        Self { mem32: mem32.map(|r| (*r, r.pci_base)), pref64: pref64.map(|r| (*r, r.pci_base)) }
    }

    /// Allocates a BAR of `size` bytes (aligned to `size.max(16384)`).
    /// Returns `(pci_bus_addr, cpu_phys_addr)`. A prefetchable 64-bit BAR goes to the
    /// prefetchable window, everything else (and it, when there is none) to the 32-bit window.
    pub fn alloc_bar(&mut self, size: u64, is_64bit: bool, prefetchable: bool) -> Result<(u64, u64), HalError> {
        if size == 0 || !size.is_power_of_two() {
            return Err(HalError::InvalidArg);
        }
        let align = size.max(BAR_MIN_ALIGN);
        let use_pref = is_64bit && prefetchable && self.pref64.is_some();
        let (range, cursor) = if use_pref { self.pref64.as_mut() } else { self.mem32.as_mut() }.ok_or(HalError::NotFound)?;
        let base = cursor.checked_next_multiple_of(align).ok_or(HalError::OutOfMemory)?;
        let end = base.checked_add(size).ok_or(HalError::OutOfMemory)?;
        if end > range.pci_end() {
            return Err(HalError::OutOfMemory);
        }
        let cpu = range.pci_to_cpu(base, size).ok_or(HalError::OutOfMemory)?;
        *cursor = end;
        Ok((base, cpu))
    }

    /// Begins/ends a 1 MiB-aligned port bridge window (`PciWindow`).
    pub fn align_bridge_window(&mut self) {
        for (_, cursor) in [self.mem32.as_mut(), self.pref64.as_mut()].into_iter().flatten() {
            *cursor = cursor.saturating_add(BRIDGE_WINDOW_ALIGN - 1) & !(BRIDGE_WINDOW_ALIGN - 1);
        }
    }

    /// The next free bus address of the 32-bit and prefetchable windows: a bridge window is the
    /// span between two calls bracketing its children, each after `align_bridge_window`.
    pub fn cursors(&self) -> (Option<u64>, Option<u64>) {
        (self.mem32.map(|(_, c)| c), self.pref64.map(|(_, c)| c))
    }
}
