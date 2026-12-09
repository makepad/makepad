//! A PCI host bridge stub: configuration mechanism #1 (`0xCF8` address, `0xCFC..0xCFF` data)
//! and the ECAM window at `0xB000_0000` (named by the MCFG table). Bus 0 holds one host bridge
//! at `00:00.0`; every other function reads as absent (`0xFFFF_FFFF`), so Linux's PCI probe
//! finds an empty bus and moves on. The guest's devices are on VirtIO-MMIO.

use crate::guest_mem::ECAM_SIZE;

pub const PCI_CONFIG_ADDRESS: u16 = 0xCF8;
pub const PCI_CONFIG_DATA: u16 = 0xCFC;
/// The id of a plain PC host bridge.
pub const HOST_BRIDGE_VENDOR: u16 = 0x8086;
pub const HOST_BRIDGE_DEVICE: u16 = 0x1237;
const CLASS_HOST_BRIDGE: u32 = 0x0600_0000;
const COMMAND_MASK: u16 = 0x0006; // memory space, bus master

#[derive(Default)]
pub struct PciHost {
    address: u32,
    command: u16,
}

impl PciHost {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn handles_port(port: u16) -> bool {
        (PCI_CONFIG_ADDRESS..PCI_CONFIG_DATA + 4).contains(&port)
    }

    /// One dword of configuration space.
    fn config_dword(&self, bus: u32, device: u32, function: u32, reg: u32) -> u32 {
        if bus != 0 || device != 0 || function != 0 {
            return u32::MAX;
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
        // Only the host bridge's command register takes writes.
        if bus == 0 && device == 0 && function == 0 && reg & !3 == 0x04 && reg & 3 == 0 && size >= 2 {
            self.command = value as u16 & COMMAND_MASK;
        }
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
