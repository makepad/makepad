use crate::{SoftVmError, RAM_BASE};

pub const GICD_BASE: u64 = 0x0800_0000;
pub const GICD_SIZE: u64 = 0x0001_0000;
pub const GICC_BASE: u64 = 0x0801_0000;
pub const GICC_SIZE: u64 = 0x0001_0000;
pub const PL011_BASE: u64 = 0x0900_0000;
pub const PL011_SIZE: u64 = 0x0000_1000;
pub const PL011_IRQ: u32 = 33;
pub const VIRTIO_CONSOLE_BASE: u64 = 0x0A00_0000;
pub const VIRTIO_CONSOLE_IRQ: u32 = 48;
pub const VIRTIO_FS_BASE: u64 = 0x0A00_1000;
pub const VIRTIO_FS_IRQ: u32 = 49;
pub const VIRTIO_SLOT_SIZE: u64 = 0x0000_1000;
pub const TIMER_VIRT_IRQ: u32 = 27;
pub const TIMER_PHYS_IRQ: u32 = 30;

pub trait Bus {
    fn read(&mut self, pa: u64, size: usize) -> Result<u64, SoftVmError>;
    fn write(&mut self, pa: u64, size: usize, val: u64) -> Result<bool, SoftVmError>;
}

#[derive(Default)]
pub struct MmioBus;

impl MmioBus {
    pub(crate) fn check_range(pa: u64, len: usize, write: bool) -> Result<(), SoftVmError> {
        if pa < RAM_BASE && len as u64 <= RAM_BASE - pa {
            Ok(())
        } else {
            Err(SoftVmError::BusFault { pa, len, write })
        }
    }
}

impl Bus for MmioBus {
    fn read(&mut self, pa: u64, size: usize) -> Result<u64, SoftVmError> {
        Self::check_range(pa, size, false)?;
        Ok(0)
    }
    fn write(&mut self, pa: u64, size: usize, _val: u64) -> Result<bool, SoftVmError> {
        Self::check_range(pa, size, true)?;
        Ok(false)
    }
}
