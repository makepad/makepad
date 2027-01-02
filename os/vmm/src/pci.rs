//! PCI configuration mechanism #1 and ECAM. The host bridge is at `00:00.0`, with an
//! optional modern VirtIO GPU at `00:01.0`, an NVMe controller at `00:02.0`, an Ethernet
//! controller at `00:03.0` and a plain display adapter at `00:04.0`. A machine that boots
//! through UEFI firmware has the bridges of a [Q35 board](q35).
//!
//! [`PciFunction`] is the configuration space the NVMe, Ethernet and display endpoints share,
//! and [`Msix`] the interrupt table of those that interrupt. No function has an INTx pin.

use crate::boot_uefi::BOARD_START;
use crate::e1000e::E1000e;
use crate::guest_mem::{RamLayout, ECAM_SIZE};
use makepad_os_core::pci::assignment;
pub(crate) mod assigned;
mod q35;
pub use assigned::AssignedDevice;
use assigned::AssignedGpu;
use q35::{Q35, LPC_DEVICE};
use crate::gop::{Gop, FRAMEBUFFER_SIZE};
use crate::irqchip::ApicMessage;
use crate::nvme::NvmeController;
use crate::snapshot::{state_fields, SaveState, SnapError, StateReader};
use crate::virtio_gpu_pci::VirtioGpuPci;
use std::ops::Range;

pub const PCI_CONFIG_ADDRESS: u16 = 0xCF8;
pub const PCI_CONFIG_DATA: u16 = 0xCFC;
/// The id of a plain PC host bridge.
pub const HOST_BRIDGE_VENDOR: u16 = 0x8086;
pub const HOST_BRIDGE_DEVICE: u16 = 0x1237;
const CLASS_HOST_BRIDGE: u32 = 0x0600_0000;
const COMMAND_MASK: u16 = 0x0006; // memory space, bus master
const CLASS_DISPLAY: u32 = 0x03;

pub(crate) const MEMORY: u16 = 1 << 1;
pub(crate) const BUS_MASTER: u16 = 1 << 2;
pub(crate) const MSIX_ENABLE: u16 = 1 << 15;
pub(crate) const FUNCTION_MASK: u16 = 1 << 14;
/// Below the VirtIO slots: where BARs of 32 bits go.
pub const PCI_WINDOW: std::ops::Range<u64> = assignment::LOW_WINDOW;
const _: () = assert!(PCI_WINDOW.end == crate::guest_mem::VIRTIO_MMIO_BASE);
/// The register BARs as the machine assigns them, unless an assigned device's are there.
/// Firmware may move them.
pub const NVME_BAR: u32 = 0xC010_0000;
pub const NIC_BAR: u32 = 0xC020_0000;
pub const GOP_BAR: u32 = 0xC100_0000;

// The emulated functions that share `PciFunction`.
const NVME_DEVICE: u32 = 2;
const NIC_DEVICE: u32 = 3;
const GOP_DEVICE: u32 = 4;

fn overlap(a: &Range<u64>, b: &Range<u64>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Writes one half (or, with `size` 8, all) of a 64-bit register.
pub(crate) fn update(addr: &mut u64, high: bool, size: u8, value: u64) {
    if size == 8 {
        *addr = value;
    } else {
        let shift = if high { 32 } else { 0 };
        *addr = (*addr & !(0xffff_ffffu64 << shift)) | (u64::from(value as u32) << shift);
    }
}

#[derive(Clone, Copy)]
struct MsixEntry {
    addr: u64,
    data: u32,
    masked: bool,
}

state_fields!(MsixEntry { addr, data, masked });

impl MsixEntry {
    fn message(self) -> Option<ApicMessage> {
        let mode = ((self.data >> 8) & 7) as u8;
        let vector = self.data as u8;
        // An MSI is only ever an interrupt in this VM, never a DMA write.
        if self.addr >> 20 != 0xfee || !matches!(mode, 0 | 1 | 4) || vector < 16 {
            return None;
        }
        Some(ApicMessage {
            vector, mode, logical: self.addr & 4 != 0, dest: (self.addr >> 12) as u8 as u32,
            level: self.data & 0x8000 != 0, shorthand: 0,
        })
    }
}

/// An MSI-X table of `N` vectors (at most 64) and its pending bits.
#[derive(Clone)]
pub(crate) struct Msix<const N: usize> {
    /// The enable and function-mask bits of the capability's message control word.
    pub control: u16,
    table: [MsixEntry; N],
    pub pending: u64,
}

impl<const N: usize> Default for Msix<N> {
    fn default() -> Self {
        const { assert!(N <= 64) };
        Self { control: 0, table: [MsixEntry { addr: 0, data: 0, masked: true }; N], pending: 0 }
    }
}

impl<const N: usize> Msix<N> {
    pub fn is_enabled(&self) -> bool {
        self.control & MSIX_ENABLE != 0
    }

    pub fn raise(&mut self, vector: u16) {
        if usize::from(vector) < N {
            self.pending |= 1 << vector;
        }
    }

    pub fn read_table(&self, off: u64, size: u8) -> u64 {
        let Some(entry) = self.table.get((off / 16) as usize) else { return 0 };
        match (off % 16, size) {
            (0, 4 | 8) => entry.addr,
            (4, 4) => entry.addr >> 32,
            (8, 4 | 8) => u64::from(entry.data) | (u64::from(entry.masked) << 32),
            (12, 4) => u64::from(entry.masked),
            _ => 0,
        }
    }

    pub fn write_table(&mut self, off: u64, size: u8, value: u64) {
        let Some(entry) = self.table.get_mut((off / 16) as usize) else { return };
        match (off % 16, size) {
            (0, 4 | 8) | (4, 4) => update(&mut entry.addr, off % 16 == 4, size, value),
            (8, 4 | 8) => {
                entry.data = value as u32;
                if size == 8 {
                    entry.masked = value & (1 << 32) != 0;
                }
            }
            (12, 4) => entry.masked = value & 1 != 0,
            _ => {}
        }
    }

    /// The pending bits, at `off` into the pending bit array.
    pub fn read_pending(&self, off: u64, size: u8) -> u64 {
        match (off, size) {
            (0, 4 | 8) => self.pending,
            (4, 4) => self.pending >> 32,
            _ => 0,
        }
    }

    /// Drains the messages of unmasked vectors. The rest stay pending, as do all of them
    /// while the function may not master the bus.
    pub fn take(&mut self, bus_master: bool) -> [Option<ApicMessage>; N] {
        let mut messages = [None; N];
        if self.pending == 0 || !bus_master || self.control != MSIX_ENABLE {
            return messages;
        }
        for (i, entry) in self.table.iter().enumerate() {
            if self.pending & (1 << i) != 0 && !entry.masked {
                self.pending &= !(1 << i);
                messages[i] = entry.message();
            }
        }
        messages
    }
}

impl<const N: usize> SaveState for Msix<N> {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        self.control.save(out)?;
        self.table.save(out)?;
        self.pending.save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.control.load(r)?;
        self.table.load(r)?;
        self.pending.load(r)?;
        if self.control & !(MSIX_ENABLE | FUNCTION_MASK) != 0 || (N < 64 && self.pending >> N != 0) {
            return Err(SnapError::Invalid);
        }
        Ok(())
    }
}

/// A memory BAR: its first register, its size (a power of two) and whether it is 64 bits wide.
pub(crate) struct Bar {
    pub index: usize,
    pub size: u32,
    pub wide: bool,
    /// The address it has before firmware or the guest moves it.
    pub base: u32,
}

/// What tells one endpoint from another.
pub(crate) struct Identity {
    pub vendor: u16,
    pub device: u16,
    /// Class code and revision, as config register 8 holds them.
    pub class: u32,
    pub subsystem: u16,
    pub bars: &'static [Bar],
    /// The MSI-X table's and pending bits' places: offset with the BAR index in bits 2:0. Not
    /// used without vectors.
    pub msix_table: u32,
    pub msix_pending: u32,
}

const CAP_MSIX: usize = 0x40;
const CAP_POWER: usize = 0x50;
const CAP_EXPRESS: usize = 0x60;
const FUNCTION_LEVEL_RESET: u8 = 0x80;

/// The configuration space of a root complex integrated endpoint with memory BARs, power
/// management and PCI Express capabilities, and MSI-X unless it has no vectors.
#[derive(Clone)]
pub(crate) struct PciFunction<const N: usize> {
    config: [u8; 256],
    /// The bits the guest may write.
    writable: [u8; 256],
    bars: &'static [Bar],
    pub msix: Msix<N>,
}

impl<const N: usize> PciFunction<N> {
    pub fn new(id: &Identity) -> Self {
        let mut this = Self { config: [0; 256], writable: [0; 256], bars: id.bars, msix: Msix::default() };
        this.set(0x00, &id.vendor.to_le_bytes());
        this.set(0x02, &id.device.to_le_bytes());
        this.set(0x06, &0x0010u16.to_le_bytes()); // capability list
        this.set(0x08, &id.class.to_le_bytes());
        this.set(0x2C, &id.vendor.to_le_bytes());
        this.set(0x2E, &id.subsystem.to_le_bytes());
        this.set(0x34, &[if N == 0 { CAP_POWER } else { CAP_MSIX } as u8]);
        this.writable[0x04..0x06].copy_from_slice(&0x0546u16.to_le_bytes());
        if id.class >> 24 == CLASS_DISPLAY {
            this.writable[0x04] |= 1; // firmware wants a display that can decode the VGA ports
        }
        this.writable[0x0C] = 0xFF; // cache line size
        this.writable[0x3C] = 0xFF; // interrupt line, a scratch byte without a pin
        for bar in id.bars {
            let at = 0x10 + 4 * bar.index;
            this.set(at, &(bar.base | if bar.wide { 4 } else { 0 }).to_le_bytes());
            this.writable[at..at + 4].copy_from_slice(&(!(bar.size - 1)).to_le_bytes());
            if bar.wide {
                this.writable[at + 4..at + 8].fill(0xFF);
            }
        }
        if N != 0 {
            this.set(CAP_MSIX, &[0x11, CAP_POWER as u8]);
            this.set(CAP_MSIX + 2, &(N as u16 - 1).to_le_bytes());
            this.set(CAP_MSIX + 4, &id.msix_table.to_le_bytes());
            this.set(CAP_MSIX + 8, &id.msix_pending.to_le_bytes());
        }
        // Version 3, D0 and D3hot. Leaving D3hot keeps the function's state.
        this.set(CAP_POWER, &[0x01, CAP_EXPRESS as u8, 0x03, 0x00, 0x08]);
        this.writable[CAP_POWER + 4] = 0x03;
        // Version 2, root complex integrated endpoint: no link registers.
        this.set(CAP_EXPRESS, &[0x10, 0x00, 0x92, 0x00]);
        this.set(CAP_EXPRESS + 4, &0x1000_8000u32.to_le_bytes()); // function level reset, role-based errors
        this.writable[CAP_EXPRESS + 8..CAP_EXPRESS + 10].copy_from_slice(&0x7FFFu16.to_le_bytes());
        this
    }

    fn set(&mut self, at: usize, bytes: &[u8]) {
        self.config[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn dword(&self, at: usize) -> u32 {
        self.config.get(at..at + 4).and_then(|b| b.try_into().ok()).map_or(0, u32::from_le_bytes)
    }

    /// Aligned dword. The extended space past 256 bytes is an empty capability list.
    pub fn config_dword(&self, reg: u32) -> u32 {
        let reg = reg as usize & !3;
        self.dword(reg) | if reg == CAP_MSIX { u32::from(self.msix.control) << 16 } else { 0 }
    }

    /// Returns `true` when the guest asked for a function level reset. The owner resets its
    /// registers, then calls [`Self::reset`].
    pub fn config_write(&mut self, reg: u32, size: u8, value: u32) -> bool {
        let reg = reg as usize;
        let mut reset = false;
        for (at, byte) in (reg..).zip(value.to_le_bytes()).take(usize::from(size).min(4 - reg % 4)) {
            let Some(mask) = self.writable.get(at) else { break };
            self.config[at] = self.config[at] & !mask | byte & mask;
            match at {
                _ if at == CAP_MSIX + 3 && N != 0 => {
                    self.msix.control = u16::from(byte) << 8 & (MSIX_ENABLE | FUNCTION_MASK);
                }
                _ if at == CAP_EXPRESS + 9 => reset = byte & FUNCTION_LEVEL_RESET != 0,
                _ => {}
            }
        }
        reset
    }

    /// A function level reset: every register the guest wrote goes back to its first value.
    pub fn reset(&mut self, id: &Identity) {
        *self = Self::new(id);
    }

    fn command(&self) -> u16 {
        // D3hot answers configuration cycles only.
        if self.config[CAP_POWER + 4] & 3 != 0 { 0 } else { self.dword(4) as u16 }
    }

    pub fn bus_master(&self) -> bool {
        self.command() & BUS_MASTER != 0
    }

    /// The BAR register index and offset of a naturally aligned access, if it hits this function.
    pub fn decode(&self, gpa: u64, size: u8) -> Option<(usize, u64)> {
        if self.command() & MEMORY == 0 || !matches!(size, 1 | 2 | 4 | 8) || gpa % u64::from(size) != 0 {
            return None;
        }
        self.bars.iter().find_map(|bar| {
            let off = gpa.checked_sub(self.bar_base(bar))?;
            (off < u64::from(bar.size)).then_some((bar.index, off))
        })
    }

    fn bar_base(&self, bar: &Bar) -> u64 {
        let at = 0x10 + 4 * bar.index;
        let high = if bar.wide { self.dword(at + 4) } else { 0 };
        u64::from(self.dword(at) & !15) | u64::from(high) << 32
    }

    fn bar_range(&self, bar: &Bar) -> Range<u64> {
        let base = self.bar_base(bar);
        base..base.saturating_add(bar.size.into())
    }

    pub fn take_msix(&mut self, out: &mut Vec<ApicMessage>) {
        let bus_master = self.bus_master();
        out.extend(self.msix.take(bus_master).into_iter().flatten());
    }
}

/// A [`PciFunction`]'s place in memory, whatever its number of vectors.
trait Decoder {
    /// The memory the function answers at now.
    fn decoded(&self) -> Vec<Range<u64>>;
    /// The same after a configuration write.
    fn decoded_after(&self, reg: u32, size: u8, value: u32) -> Vec<Range<u64>>;
    /// Moves every BAR that is on one of the `taken` ranges to free memory, and adds them all.
    /// `None` if there is no room.
    fn place_bars(&mut self, taken: &mut Vec<Range<u64>>) -> Option<()>;
}

impl<const N: usize> Decoder for PciFunction<N> {
    fn decoded(&self) -> Vec<Range<u64>> {
        if self.command() & MEMORY == 0 {
            return Vec::new();
        }
        self.bars.iter().map(|bar| self.bar_range(bar)).collect()
    }

    fn decoded_after(&self, reg: u32, size: u8, value: u32) -> Vec<Range<u64>> {
        let mut after = self.clone();
        after.config_write(reg, size, value);
        after.decoded()
    }

    fn place_bars(&mut self, taken: &mut Vec<Range<u64>>) -> Option<()> {
        for bar in self.bars {
            let size = u64::from(bar.size);
            let mut range = self.bar_range(bar);
            if taken.iter().any(|other| overlap(&range, other)) {
                let mut base = PCI_WINDOW.start.next_multiple_of(size);
                while let Some(other) = taken.iter().find(|other| overlap(&(base..base + size), other)) {
                    base = other.end.next_multiple_of(size);
                }
                range = base..base + size;
                if range.end > BOARD_START {
                    return None;
                }
                self.config_write(0x10 + 4 * bar.index as u32, 4, base as u32);
            }
            taken.push(range);
        }
        Some(())
    }
}

impl<const N: usize> SaveState for PciFunction<N> {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        out.extend_from_slice(&self.config);
        self.msix.save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        let saved = r.take(self.config.len())?;
        // The read-only bytes identify the function the guest found.
        if saved.iter().zip(&self.config).zip(&self.writable).any(|((a, b), mask)| (a ^ b) & !mask != 0) {
            return Err(SnapError::Layout);
        }
        self.config.copy_from_slice(saved);
        self.msix.load(r)
    }
}

#[derive(Default)]
pub struct PciHost {
    address: u32,
    command: u16,
    pub gpu: Option<Box<VirtioGpuPci>>,
    assigned: Option<Box<AssignedGpu>>,
    pub nvme: Option<Box<NvmeController>>,
    pub nic: Option<Box<E1000e>>,
    pub gop: Option<Box<Gop>>,
    q35: Option<Q35>,
    clash_reported: bool,
}

// GPU contexts, queue ownership and live aperture translations belong to
// one VM. Never save a partial function or clone a host GPU handle.
impl SaveState for PciHost {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        if self.gpu.is_some() || self.assigned.is_some() {
            return Err(SnapError::Busy);
        }
        self.address.save(out)?;
        self.command.save(out)?;
        if let Some(nvme) = &self.nvme {
            nvme.save(out)?;
        }
        if let Some(nic) = &self.nic {
            nic.save(out)?;
        }
        if let Some(gop) = &self.gop {
            gop.save(out)?;
        }
        if let Some(q35) = &self.q35 {
            q35.save(out)?;
        }
        Ok(())
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        if self.gpu.is_some() || self.assigned.is_some() {
            return Err(SnapError::Busy);
        }
        self.address.load(r)?;
        self.command.load(r)?;
        // The caller attached the functions the saved machine had.
        if let Some(nvme) = &mut self.nvme {
            nvme.load(r)?;
        }
        if let Some(nic) = &mut self.nic {
            nic.load(r)?;
        }
        if let Some(gop) = &mut self.gop {
            gop.load(r)?;
        }
        if let Some(q35) = &mut self.q35 {
            q35.load(r)?;
        }
        // What the configuration writes of a running machine never let happen.
        let screen = self.gop.as_ref().and_then(|gop| gop.slot());
        if self.q35.as_ref().is_some_and(|q35| !self.ecam_fits(q35)) || screen.is_some_and(|gpa| !self.framebuffer_fits(gpa)) {
            return Err(SnapError::Invalid);
        }
        Ok(())
    }
}

impl PciHost {
    pub fn new() -> Self {
        Self::default()
    }

    /// The board a UEFI firmware expects, with a display.
    pub(crate) fn install_q35(&mut self, ram: RamLayout) {
        self.q35 = Some(Q35::new(ram));
        self.gop = Some(Box::new(Gop::new()));
    }

    /// Where the ECAM window is now, if the guest can move it and has not turned it off.
    pub(crate) fn ecam_base(&self) -> Option<u64> {
        self.q35.as_ref()?.ecam_base()
    }

    fn decoder(&self, device: u32) -> Option<&dyn Decoder> {
        match device {
            NVME_DEVICE => self.nvme.as_ref().map(|nvme| &nvme.pci as &dyn Decoder),
            NIC_DEVICE => self.nic.as_ref().map(|nic| &nic.pci as &dyn Decoder),
            GOP_DEVICE => self.gop.as_ref().map(|gop| &gop.pci as &dyn Decoder),
            _ => None,
        }
    }

    /// The memory `devices` answer at.
    fn decoded(&self, devices: &'static [u32]) -> impl Iterator<Item = Range<u64>> + '_ {
        devices.iter().filter_map(|&device| self.decoder(device)).flat_map(|function| function.decoded())
    }

    /// The assigned device's BARs and the framebuffer's RAM slot. They are mapped into the
    /// guest, and so hide whatever else is there.
    fn mapped(&self) -> impl Iterator<Item = Range<u64>> + '_ {
        let screen = self.gop.as_ref().and_then(|gop| gop.slot()).map(|gpa| gpa..gpa + FRAMEBUFFER_SIZE);
        self.assigned.iter().flat_map(|gpu| gpu.bars()).chain(screen)
    }

    /// Whether the bridge's ECAM window, if it is on, covers nothing else.
    fn ecam_fits(&self, q35: &Q35) -> bool {
        let Some(window) = q35.ecam_window() else { return true };
        let devices = self.decoded(&[NVME_DEVICE, NIC_DEVICE, GOP_DEVICE]);
        !q35.fixed().into_iter().chain(self.mapped()).chain(devices).any(|other| overlap(&window, &other))
    }

    /// Whether a RAM slot for the framebuffer at `gpa` covers nothing but the display's own BAR.
    pub(crate) fn framebuffer_fits(&self, gpa: u64) -> bool {
        let slot = gpa..gpa + FRAMEBUFFER_SIZE;
        let board = self.q35.iter().flat_map(|q35| q35.fixed().into_iter().chain(q35.ecam_window()));
        let assigned = self.assigned.iter().flat_map(|gpu| gpu.bars());
        !board.chain(assigned).chain(self.decoded(&[NVME_DEVICE, NIC_DEVICE])).any(|other| overlap(&slot, &other))
    }

    /// Whether a configuration write would make an emulated function answer at memory that is
    /// mapped for another or in the ECAM window. BARs of a function that is off may be anywhere.
    fn clashes(&self, device: u32, reg: u32, size: u8, value: u32) -> bool {
        let (Some(q35), Some(function)) = (&self.q35, self.decoder(device)) else { return false };
        let decoded = function.decoded_after(reg, size, value);
        // The framebuffer's slot is where its own BAR is.
        let own = self.gop.as_ref().and_then(|gop| gop.slot()).filter(|_| device == GOP_DEVICE);
        self.mapped().filter(|range| Some(range.start) != own).chain(q35.ecam_window())
            .any(|other| decoded.iter().any(|range| overlap(range, &other)))
    }

    pub(crate) fn assign(&mut self, device: Box<dyn AssignedDevice>, high: std::ops::Range<u64>)
        -> Result<Option<std::ops::Range<u64>>, crate::VmmError> {
        // Only a board with firmware has room for more functions.
        let shared = self.q35.is_none() && (self.nvme.is_some() || self.nic.is_some());
        if self.assigned.is_some() || self.gpu.is_some() || shared {
            return Err(crate::VmmError::Config("assigned endpoint needs a private PCI root"));
        }
        let gpu = AssignedGpu::new(device, high)?;
        let window = gpu.window();
        let mut taken: Vec<_> = gpu.bars().collect();
        let functions = [
            self.nvme.as_mut().map(|nvme| &mut nvme.pci as &mut dyn Decoder),
            self.nic.as_mut().map(|nic| &mut nic.pci as &mut dyn Decoder),
            self.gop.as_mut().map(|gop| &mut gop.pci as &mut dyn Decoder),
        ];
        for function in functions.into_iter().flatten() {
            function.place_bars(&mut taken).ok_or(crate::VmmError::Layout("no room for BARs beside the assigned device's"))?;
        }
        self.assigned = Some(Box::new(gpu));
        Ok(window)
    }

    pub(crate) fn has_assignment(&self) -> bool { self.assigned.is_some() }

    pub(crate) fn assignment_faulted(&self) -> bool {
        self.assigned.as_ref().is_some_and(|gpu| gpu.faulted())
    }

    /// Hand off the physical owner so reset and IRQ joins run outside the bus lock.
    pub(crate) fn take_assignment(&mut self) -> Option<Box<dyn AssignedDevice>> {
        self.assigned.take().map(|gpu| gpu.device)
    }

    pub fn handles_port(port: u16) -> bool {
        // The address register takes a dword at CF8. CF9 is the ACPI reset port.
        port == PCI_CONFIG_ADDRESS || (PCI_CONFIG_DATA..PCI_CONFIG_DATA + 4).contains(&port)
    }

    /// One dword of configuration space.
    fn config_dword(&self, bus: u32, device: u32, function: u32, reg: u32) -> u32 {
        match (bus, device, function) {
            (0, 0, 0) => if let Some(q35) = &self.q35 {
                return q35.host_dword(reg);
            },
            (0, 1, 0) => return self.assigned.as_ref().map_or_else(
                || self.gpu.as_ref().map_or(u32::MAX, |gpu| gpu.config_dword(reg)),
                |device| device.config_dword(reg),
            ),
            (0, NVME_DEVICE, 0) => return self.nvme.as_ref().map_or(u32::MAX, |nvme| nvme.config_dword(reg)),
            (0, NIC_DEVICE, 0) => return self.nic.as_ref().map_or(u32::MAX, |nic| nic.config_dword(reg)),
            (0, GOP_DEVICE, 0) => return self.gop.as_ref().map_or(u32::MAX, |gop| gop.config_dword(reg)),
            (0, LPC_DEVICE, 0) if self.q35.is_some() => return Q35::lpc_dword(reg),
            _ => return u32::MAX,
        }
        match reg & !3 {
            0x00 => u32::from(HOST_BRIDGE_VENDOR) | (u32::from(HOST_BRIDGE_DEVICE) << 16),
            0x04 => u32::from(self.command),
            0x08 => CLASS_HOST_BRIDGE | 0x02, // revision 2
            0x0C => 0, // header type 0, single function
            0x2C => u32::from(HOST_BRIDGE_VENDOR) | (u32::from(HOST_BRIDGE_DEVICE) << 16),
            _ => 0,
        }
    }

    /// A write that would put one thing on top of another in memory changes nothing.
    fn config_write(&mut self, bus: u32, device: u32, function: u32, reg: u32, size: u8, value: u32) {
        if (bus, function) == (0, 0) && self.clashes(device, reg, size, value) {
            return self.report_clash(device, reg, value);
        }
        match (bus, device, function) {
            (0, 0, 0) if self.q35.is_some() => {
                let written = self.q35.as_ref().map(|q35| q35.written(reg, size, value));
                if written.as_ref().is_some_and(|q35| !self.ecam_fits(q35)) {
                    return self.report_clash(device, reg, value);
                }
                self.q35 = written;
            }
            (0, 0, 0) if reg == 0x04 && size >= 2 => self.command = value as u16 & COMMAND_MASK,
            (0, 1, 0) => if let Some(device) = &mut self.assigned {
                device.config_write(reg, size, value);
            } else if let Some(gpu) = &mut self.gpu {
                gpu.config_write(reg, size, value);
            },
            (0, NVME_DEVICE, 0) => if let Some(nvme) = &mut self.nvme {
                nvme.config_write(reg, size, value);
            },
            (0, NIC_DEVICE, 0) => if let Some(nic) = &mut self.nic {
                nic.config_write(reg, size, value);
            },
            (0, GOP_DEVICE, 0) => if let Some(gop) = &mut self.gop {
                gop.config_write(reg, size, value);
            },
            _ => {}
        }
    }

    /// Tells the host once: a guest may try as often as it likes.
    fn report_clash(&mut self, device: u32, reg: u32, value: u32) {
        if !std::mem::replace(&mut self.clash_reported, true) {
            eprintln!("PCI device {device}: {value:#x} in register {reg:#x} would cover other memory and is ignored");
        }
    }

    /// A memory access no fixed device claimed: the function whose BAR holds `gpa`, if any.
    pub fn mmio_read(&mut self, gpa: u64, size: u8) -> u64 {
        if let Some(offset) = self.q35.as_ref().and_then(|q35| q35.ecam_offset(gpa)) {
            return self.ecam_read(offset, size);
        }
        if let Some(value) = self.nvme.as_ref().and_then(|nvme| nvme.mmio_read(gpa, size)) {
            return value;
        }
        if let Some(value) = self.nic.as_mut().and_then(|nic| nic.mmio_read(gpa, size)) {
            return value;
        }
        if let Some(value) = self.gop.as_mut().and_then(|gop| gop.mmio_read(gpa, size)) {
            return value;
        }
        if let Some(device) = &self.assigned { return device.read(gpa, size); }
        self.gpu.as_ref().map_or(u64::MAX, |gpu| gpu.mmio_read(gpa, size))
    }

    pub fn mmio_write(&mut self, gpa: u64, size: u8, value: u64) {
        if let Some(offset) = self.q35.as_ref().and_then(|q35| q35.ecam_offset(gpa)) {
            return self.ecam_write(offset, size, value);
        }
        if self.nvme.as_mut().is_some_and(|nvme| nvme.mmio_write(gpa, size, value))
            || self.nic.as_mut().is_some_and(|nic| nic.mmio_write(gpa, size, value))
            || self.gop.as_mut().is_some_and(|gop| gop.mmio_write(gpa, size, value)) {
            return;
        }
        if let Some(device) = &mut self.assigned {
            device.write(gpa, size, value);
        } else if let Some(gpu) = &mut self.gpu {
            gpu.mmio_write(gpa, size, value);
        }
    }

    /// Event-loop service: completions of every function's worker, queued frames.
    pub fn poll(&mut self) {
        if let Some(gpu) = &mut self.gpu {
            gpu.poll();
        }
        if let Some(nvme) = &mut self.nvme {
            nvme.poll();
        }
        if let Some(nic) = &mut self.nic {
            nic.poll();
        }
    }

    /// Finishes all disk work the guest started, so that the state can be saved. Blocks.
    pub fn settle(&mut self) {
        if let Some(nvme) = &mut self.nvme {
            nvme.settle();
        }
    }

    /// Stops the disk worker. Blocks until it has ended.
    pub fn stop(&mut self) {
        if let Some(nvme) = &mut self.nvme {
            nvme.stop();
        }
    }

    /// The interrupts the functions raised since the last call.
    pub fn take_msix(&mut self) -> Vec<ApicMessage> {
        let mut messages = Vec::new();
        if let Some(device) = &mut self.assigned {
            device.take_msix(&mut messages);
        }
        if let Some(gpu) = &mut self.gpu {
            messages.extend(gpu.take_msix().into_iter().flatten());
        }
        if let Some(nvme) = &mut self.nvme {
            nvme.take_msix(&mut messages);
        }
        if let Some(nic) = &mut self.nic {
            nic.take_msix(&mut messages);
        }
        messages
    }

    /// Extracts `size` bytes at byte `reg & 3` of a dword.
    fn narrow(dword: u32, reg: u32, size: u8) -> u32 {
        let shifted = dword >> (8 * (reg & 3));
        match size {
            1 => shifted & 0xFF,
            2 => shifted & 0xFFFF,
            _ => shifted,
        }
    }

    pub fn pio_read(&self, port: u16, size: u8) -> u32 {
        if port == PCI_CONFIG_ADDRESS && size == 4 {
            return self.address;
        }
        if !(PCI_CONFIG_DATA..PCI_CONFIG_DATA + 4).contains(&port) || self.address & (1 << 31) == 0 {
            return u32::MAX;
        }
        let a = self.address;
        let reg = (a & 0xFC) | u32::from(port - PCI_CONFIG_DATA);
        Self::narrow(self.config_dword((a >> 16) & 0xFF, (a >> 11) & 0x1F, (a >> 8) & 7, reg), reg, size)
    }

    pub fn pio_write(&mut self, port: u16, size: u8, value: u32) {
        if port == PCI_CONFIG_ADDRESS && size == 4 {
            self.address = value & 0x80FF_FFFC;
        } else if (PCI_CONFIG_DATA..PCI_CONFIG_DATA + 4).contains(&port) && self.address & (1 << 31) != 0 {
            let a = self.address;
            let reg = (a & 0xFC) | u32::from(port - PCI_CONFIG_DATA);
            self.config_write((a >> 16) & 0xFF, (a >> 11) & 0x1F, (a >> 8) & 7, reg, size, value);
        }
    }

    /// A read at `offset` into the ECAM window.
    pub fn ecam_read(&self, offset: u64, size: u8) -> u64 {
        if offset >= ECAM_SIZE {
            return u64::MAX;
        }
        let (bus, device, function, reg) = ((offset >> 20) as u32, ((offset >> 15) & 0x1F) as u32, ((offset >> 12) & 7) as u32, (offset & 0xFFF) as u32);
        u64::from(Self::narrow(self.config_dword(bus, device, function, reg), reg, size.min(4)))
    }

    pub fn ecam_write(&mut self, offset: u64, size: u8, value: u64) {
        if offset < ECAM_SIZE {
            let (bus, device, function, reg) = ((offset >> 20) as u32, ((offset >> 15) & 0x1F) as u32, ((offset >> 12) & 7) as u32, (offset & 0xFFF) as u32);
            self.config_write(bus, device, function, reg, size, value as u32);
        }
    }
}

#[test]
fn snapshot_restores_selected_pci_register_and_command() {
    let mut pci = PciHost::new();
    pci.pio_write(PCI_CONFIG_ADDRESS, 4, 0x8000_0004);
    pci.pio_write(PCI_CONFIG_DATA, 2, u32::from(COMMAND_MASK));
    let mut restored = PciHost::new();
    crate::snapshot::round_trip(&pci, &mut restored);
    assert_eq!(restored.pio_read(PCI_CONFIG_DATA, 2), u32::from(COMMAND_MASK));
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: Identity = Identity {
        vendor: 0x1234, device: 0x5678, class: 0x0108_0201, subsystem: 9,
        bars: &[Bar { index: 0, size: 0x4000, wide: true, base: NVME_BAR }, Bar { index: 2, size: 0x1000, wide: false, base: NIC_BAR }],
        msix_table: 0x2000, msix_pending: 0x3000 | 2,
    };

    #[test]
    fn function_sizes_bars_moves_them_and_resets() {
        let mut f = PciFunction::<4>::new(&ID);
        assert_eq!((f.config_dword(0), f.config_dword(8), f.config_dword(0x2C)), (0x5678_1234, 0x0108_0201, 0x0009_1234));
        // Every capability, by its chain.
        let (mut at, mut caps) = (f.config_dword(0x34) & 0xFF, Vec::new());
        while at != 0 {
            caps.push(f.config_dword(at) as u8);
            at = f.config_dword(at) >> 8 & 0xFF;
        }
        assert_eq!(caps, [0x11, 0x01, 0x10]);
        assert_eq!(f.config_dword(CAP_MSIX as u32) >> 16, 3, "four vectors");

        for (reg, size) in [(0x10, 0xFFFF_C004), (0x14, 0xFFFF_FFFF), (0x18, 0xFFFF_F000), (0x1C, 0), (0x30, 0)] {
            f.config_write(reg, 4, u32::MAX);
            assert_eq!(f.config_dword(reg), size, "BAR at {reg:#x}");
        }
        f.config_write(0x10, 4, 0x1000_0000);
        f.config_write(0x14, 4, 0x12);
        f.config_write(0x18, 4, NIC_BAR);
        assert_eq!(f.decode(0x12_1000_0000, 4), None, "memory decoding is off");
        f.config_write(4, 2, 0xFFFF);
        assert_eq!(f.config_dword(4), 0x0010_0546);
        assert_eq!((f.decode(0x12_1000_3FFC, 4), f.decode(0x12_1000_4000, 4)), (Some((0, 0x3FFC)), None));
        assert_eq!((f.decode(NIC_BAR.into(), 8), f.decode(u64::from(NIC_BAR) + 2, 4)), (Some((2, 0)), None));
        f.config_write(0, 4, 0);
        assert_eq!(f.config_dword(0), 0x5678_1234, "read-only");

        // Vectors wait for their mask, the function's mask and bus mastering.
        f.msix.write_table(16, 8, 0xFEE0_1000);
        f.msix.write_table(24, 8, 0x55);
        f.msix.raise(1);
        f.msix.raise(2);
        f.msix.raise(4);
        let mut out = Vec::new();
        f.config_write(0x42, 2, 0xC000);
        f.take_msix(&mut out);
        assert!(out.is_empty());
        f.config_write(0x43, 1, 0x80);
        f.take_msix(&mut out);
        assert_eq!(out.drain(..).map(|m| (m.vector, m.dest)).collect::<Vec<_>>(), [(0x55, 1)]);
        assert_eq!(f.msix.read_pending(0, 8), 4);

        let mut copy = PciFunction::<4>::new(&ID);
        crate::snapshot::round_trip(&f, &mut copy);
        assert_eq!(copy.decode(0x12_1000_0000, 4), Some((0, 0)));
        let mut other = PciFunction::<4>::new(&Identity { device: 1, ..ID });
        let mut bytes = Vec::new();
        f.save(&mut bytes).unwrap();
        assert_eq!(other.load(&mut StateReader::new(&bytes)), Err(SnapError::Layout));

        // D3hot hides the BARs and keeps the registers; a function level reset does not.
        f.config_write(0x54, 1, 3);
        assert_eq!((f.decode(0x12_1000_0000, 4), f.bus_master()), (None, false));
        f.config_write(0x54, 1, 0);
        assert_eq!(f.decode(0x12_1000_0000, 4), Some((0, 0)));
        assert!(f.config_write(0x68, 2, 0x8000));
        f.reset(&ID);
        assert_eq!((f.config_dword(0x10), f.config_dword(4), f.msix.pending), (NVME_BAR | 4, 0x0010_0000, 0));
    }
}
