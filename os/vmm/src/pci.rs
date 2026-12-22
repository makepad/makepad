//! PCI configuration mechanism #1 and ECAM. The host bridge is at `00:00.0`, with an
//! optional modern VirtIO GPU at `00:01.0`, an NVMe controller at `00:02.0` and an Ethernet
//! controller at `00:03.0`.
//!
//! [`PciFunction`] is the configuration space the NVMe and Ethernet endpoints share, and
//! [`Msix`] the interrupt table all three use. No function has an INTx pin.

use crate::e1000e::E1000e;
use crate::guest_mem::ECAM_SIZE;
use makepad_os_core::pci::assignment;
mod assigned;
pub use assigned::AssignedDevice;
use assigned::AssignedGpu;
use crate::irqchip::ApicMessage;
use crate::nvme::NvmeController;
use crate::snapshot::{state_fields, SaveState, SnapError, StateReader};
use crate::virtio_gpu_pci::VirtioGpuPci;

pub const PCI_CONFIG_ADDRESS: u16 = 0xCF8;
pub const PCI_CONFIG_DATA: u16 = 0xCFC;
/// The id of a plain PC host bridge.
pub const HOST_BRIDGE_VENDOR: u16 = 0x8086;
pub const HOST_BRIDGE_DEVICE: u16 = 0x1237;
const CLASS_HOST_BRIDGE: u32 = 0x0600_0000;
const COMMAND_MASK: u16 = 0x0006; // memory space, bus master

pub(crate) const MEMORY: u16 = 1 << 1;
pub(crate) const BUS_MASTER: u16 = 1 << 2;
pub(crate) const MSIX_ENABLE: u16 = 1 << 15;
pub(crate) const FUNCTION_MASK: u16 = 1 << 14;
/// Below the VirtIO slots: where BARs of 32 bits go.
pub const PCI_WINDOW: std::ops::Range<u64> = assignment::LOW_WINDOW;
const _: () = assert!(PCI_WINDOW.end == crate::guest_mem::VIRTIO_MMIO_BASE);
/// The register BARs as the machine assigns them, in the hole above the GPU's. Firmware may
/// move them anywhere.
pub const NVME_BAR: u32 = 0xC010_0000;
pub const NIC_BAR: u32 = 0xC020_0000;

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
    /// The MSI-X table's and pending bits' places: offset with the BAR index in bits 2:0.
    pub msix_table: u32,
    pub msix_pending: u32,
}

const CAP_MSIX: usize = 0x40;
const CAP_POWER: usize = 0x50;
const CAP_EXPRESS: usize = 0x60;
const FUNCTION_LEVEL_RESET: u8 = 0x80;

/// The configuration space of a root complex integrated endpoint with memory BARs, power
/// management, PCI Express and MSI-X capabilities.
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
        this.set(0x34, &[CAP_MSIX as u8]);
        this.writable[0x04..0x06].copy_from_slice(&0x0546u16.to_le_bytes());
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
        this.set(CAP_MSIX, &[0x11, CAP_POWER as u8]);
        this.set(CAP_MSIX + 2, &(N as u16 - 1).to_le_bytes());
        this.set(CAP_MSIX + 4, &id.msix_table.to_le_bytes());
        this.set(CAP_MSIX + 8, &id.msix_pending.to_le_bytes());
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
                _ if at == CAP_MSIX + 3 => {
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
            let at = 0x10 + 4 * bar.index;
            let high = if bar.wide { self.dword(at + 4) } else { 0 };
            let base = u64::from(self.dword(at) & !15) | u64::from(high) << 32;
            let off = gpa.checked_sub(base)?;
            (off < u64::from(bar.size)).then_some((bar.index, off))
        })
    }

    pub fn take_msix(&mut self, out: &mut Vec<ApicMessage>) {
        let bus_master = self.bus_master();
        out.extend(self.msix.take(bus_master).into_iter().flatten());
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
        Ok(())
    }
}

impl PciHost {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn assign(&mut self, device: Box<dyn AssignedDevice>, high: std::ops::Range<u64>)
        -> Result<Option<std::ops::Range<u64>>, crate::VmmError> {
        if self.assigned.is_some() || self.gpu.is_some() || self.nvme.is_some() || self.nic.is_some() {
            return Err(crate::VmmError::Config("assigned endpoint needs a private PCI root"));
        }
        let gpu = AssignedGpu::new(device, high)?;
        let window = gpu.window();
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
            (0, 0, 0) => {}
            (0, 1, 0) => return self.assigned.as_ref().map_or_else(
                || self.gpu.as_ref().map_or(u32::MAX, |gpu| gpu.config_dword(reg)),
                |device| device.config_dword(reg),
            ),
            (0, 2, 0) => return self.nvme.as_ref().map_or(u32::MAX, |nvme| nvme.config_dword(reg)),
            (0, 3, 0) => return self.nic.as_ref().map_or(u32::MAX, |nic| nic.config_dword(reg)),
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

    fn config_write(&mut self, bus: u32, device: u32, function: u32, reg: u32, size: u8, value: u32) {
        match (bus, device, function) {
            (0, 0, 0) if reg == 0x04 && size >= 2 => self.command = value as u16 & COMMAND_MASK,
            (0, 1, 0) => if let Some(device) = &mut self.assigned {
                device.config_write(reg, size, value);
            } else if let Some(gpu) = &mut self.gpu {
                gpu.config_write(reg, size, value);
            },
            (0, 2, 0) => if let Some(nvme) = &mut self.nvme {
                nvme.config_write(reg, size, value);
            },
            (0, 3, 0) => if let Some(nic) = &mut self.nic {
                nic.config_write(reg, size, value);
            },
            _ => {}
        }
    }

    /// A memory access no fixed device claimed: the function whose BAR holds `gpa`, if any.
    pub fn mmio_read(&mut self, gpa: u64, size: u8) -> u64 {
        if let Some(value) = self.nvme.as_ref().and_then(|nvme| nvme.mmio_read(gpa, size)) {
            return value;
        }
        if let Some(value) = self.nic.as_mut().and_then(|nic| nic.mmio_read(gpa, size)) {
            return value;
        }
        if let Some(device) = &self.assigned { return device.read(gpa, size); }
        self.gpu.as_ref().map_or(u64::MAX, |gpu| gpu.mmio_read(gpa, size))
    }

    pub fn mmio_write(&mut self, gpa: u64, size: u8, value: u64) {
        if self.nvme.as_mut().is_some_and(|nvme| nvme.mmio_write(gpa, size, value))
            || self.nic.as_mut().is_some_and(|nic| nic.mmio_write(gpa, size, value)) {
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
