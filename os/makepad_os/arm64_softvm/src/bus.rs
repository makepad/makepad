use crate::{
    dev::{virtio_mmio::VirtioDevice, GicV2, Pl011Uart, VirtioConsoleDevice, VirtioFsDevice, VirtioMmio, MAX_CHAINS_PER_POLL},
    GuestRam, SoftVmError, VmAuditRing, RAM_BASE,
};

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

/// Physical MMIO below `RAM_BASE`. Unclaimed addresses read as zero and
/// ignore writes. A write returns true when it can change an interrupt line
/// or needs a VirtIO service before the next instruction.
pub struct MmioBus {
    pub gic: GicV2,
    pub uart: Pl011Uart,
    /// Slot 0: multiport `virtio-console` at `VIRTIO_CONSOLE_BASE`, SPI 48.
    pub virtio_console: VirtioMmio<VirtioConsoleDevice>,
    /// Slot 1: `virtio-fs` at `VIRTIO_FS_BASE`, SPI 49.
    pub virtio_fs: VirtioMmio<VirtioFsDevice>,
    /// Budget units VirtIO work served from `SoftVm::sync_irqs` has spent and
    /// the host has not charged yet (`take_virtio_cost`).
    pub virtio_cost_pending: u64,
    /// Which slot a bus service starts with; it alternates for fairness.
    virtio_fs_first: bool,
    /// Every `Bus::write` call, so tests can prove a faulting store sent none.
    #[cfg(test)]
    pub(crate) writes: u64,
    /// A RAM page whose store preflight fails as if making it private ran out
    /// of memory, so tests reach that error path.
    #[cfg(test)]
    pub(crate) fail_preflight_page: Option<u64>,
}

impl Default for MmioBus {
    fn default() -> Self {
        Self {
            gic: GicV2::default(),
            uart: Pl011Uart::default(),
            virtio_console: VirtioMmio::new(VirtioConsoleDevice::new(), 0),
            virtio_fs: VirtioMmio::new(VirtioFsDevice::default(), 1),
            virtio_cost_pending: 0,
            virtio_fs_first: false,
            #[cfg(test)]
            writes: 0,
            #[cfg(test)]
            fail_preflight_page: None,
        }
    }
}

/// Serves one slot if `all` or it has a notify pending, within what is left
/// of the bus's chains and budget; the budget units it spent.
fn service_slot<D: VirtioDevice>(
    slot: &mut VirtioMmio<D>,
    ram: &mut GuestRam,
    audit: &mut VmAuditRing,
    wall_ns: u64,
    left: (&mut usize, &mut u64),
    all: bool,
) -> u64 {
    if all || slot.has_pending_notify() {
        slot.service_bounded(ram, audit, wall_ns, left.0, left.1)
    } else {
        0
    }
}

impl MmioBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drives SPI 48 and SPI 49 from the two VirtIO slots.
    pub fn sync_virtio_irqs(&mut self) {
        self.gic.set_irq_level(VIRTIO_CONSOLE_IRQ, self.virtio_console.irq_asserted());
        self.gic.set_irq_level(VIRTIO_FS_IRQ, self.virtio_fs.irq_asserted());
    }

    /// Serves the VirtIO slots in turn (the first slot alternates), sharing
    /// one `MAX_CHAINS_PER_POLL` allowance and `budget` for the whole bus; a
    /// slot cut short keeps its notify pending. `all` serves a slot without
    /// a pending notify too. Charges `budget`, updates both SPIs and returns
    /// the budget units spent.
    fn service_virtio(&mut self, ram: &mut GuestRam, audit: &mut VmAuditRing, wall_ns: u64, budget: &mut u64, all: bool) -> u64 {
        let mut chains = MAX_CHAINS_PER_POLL;
        let initial_budget = *budget;
        let fs_first = self.virtio_fs_first;
        self.virtio_fs_first = !fs_first;
        let mut cost = 0u64;
        for fs in [fs_first, !fs_first] {
            let left = (&mut chains, &mut *budget);
            cost = cost.saturating_add(if fs {
                service_slot(&mut self.virtio_fs, ram, audit, wall_ns, left, all)
            } else {
                service_slot(&mut self.virtio_console, ram, audit, wall_ns, left, all)
            });
        }
        self.sync_virtio_irqs();
        debug_assert!(cost <= initial_budget, "virtio services spent {cost} of a budget of {initial_budget}");
        cost
    }

    /// Serves both VirtIO slots (host data, guest chains) within the bus
    /// allowance and `budget`; returns the budget units spent.
    pub fn poll_virtio(&mut self, ram: &mut GuestRam, audit: &mut VmAuditRing, wall_ns: u64, budget: &mut u64) -> u64 {
        self.service_virtio(ram, audit, wall_ns, budget, true)
    }

    /// Serves only the slots the guest notified (or left with more work)
    /// within the bus allowance and `budget`; returns the budget units spent.
    pub fn service_notified_virtio(&mut self, ram: &mut GuestRam, audit: &mut VmAuditRing, wall_ns: u64, budget: &mut u64) -> u64 {
        self.service_virtio(ram, audit, wall_ns, budget, false)
    }

    /// A VirtIO slot has a notify pending or work a capped service left.
    pub fn virtio_work_pending(&self) -> bool {
        self.virtio_console.has_pending_notify() || self.virtio_fs.has_pending_notify()
    }

    /// Takes the VirtIO cost `SoftVm::sync_irqs` recorded, for the host to charge.
    pub fn take_virtio_cost(&mut self) -> u64 {
        core::mem::take(&mut self.virtio_cost_pending)
    }

    pub(crate) fn check_range(pa: u64, len: usize, write: bool) -> Result<(), SoftVmError> {
        if pa < RAM_BASE && len as u64 <= RAM_BASE - pa {
            Ok(())
        } else {
            Err(SoftVmError::BusFault { pa, len, write })
        }
    }
}

fn within(pa: u64, base: u64, size: u64) -> Option<u64> {
    pa.checked_sub(base).filter(|&off| off < size)
}

/// One bus transaction moves 1, 2, 4 or 8 bytes.
fn transaction(pa: u64, size: usize, write: bool) -> Result<(), SoftVmError> {
    if matches!(size, 1 | 2 | 4 | 8) {
        MmioBus::check_range(pa, size, write)
    } else {
        Err(SoftVmError::BusFault { pa, len: size, write })
    }
}

impl Bus for MmioBus {
    fn read(&mut self, pa: u64, size: usize) -> Result<u64, SoftVmError> {
        transaction(pa, size, false)?;
        Ok(if let Some(off) = within(pa, GICD_BASE, GICD_SIZE) {
            self.gic.read_dist(off, size)
        } else if let Some(off) = within(pa, GICC_BASE, GICC_SIZE) {
            self.gic.read_cpu(off, size)
        } else if let Some(off) = within(pa, PL011_BASE, PL011_SIZE) {
            // A read can drain RX and drop SPI 33: the GIC sees it at once.
            let value = self.uart.read(off, size);
            self.gic.set_irq_level(PL011_IRQ, self.uart.irq_asserted());
            value
        } else if let Some(off) = within(pa, VIRTIO_CONSOLE_BASE, VIRTIO_SLOT_SIZE) {
            self.virtio_console.mmio_read(off, size)
        } else if let Some(off) = within(pa, VIRTIO_FS_BASE, VIRTIO_SLOT_SIZE) {
            self.virtio_fs.mmio_read(off, size)
        } else {
            0
        })
    }

    fn write(&mut self, pa: u64, size: usize, val: u64) -> Result<bool, SoftVmError> {
        #[cfg(test)]
        {
            self.writes += 1;
        }
        transaction(pa, size, true)?;
        Ok(if let Some(off) = within(pa, GICD_BASE, GICD_SIZE) {
            self.gic.write_dist(off, size, val);
            true
        } else if let Some(off) = within(pa, GICC_BASE, GICC_SIZE) {
            self.gic.write_cpu(off, size, val);
            true
        } else if let Some(off) = within(pa, PL011_BASE, PL011_SIZE) {
            let resample = self.uart.write(off, size, val);
            self.gic.set_irq_level(PL011_IRQ, self.uart.irq_asserted());
            resample
        } else if let Some(off) = within(pa, VIRTIO_CONSOLE_BASE, VIRTIO_SLOT_SIZE) {
            // ACK and reset drop the SPI at once; a notify resamples so
            // `sync_irqs` serves the queue before the next instruction.
            let resample = self.virtio_console.mmio_write(off, size, val);
            self.gic.set_irq_level(VIRTIO_CONSOLE_IRQ, self.virtio_console.irq_asserted());
            resample
        } else if let Some(off) = within(pa, VIRTIO_FS_BASE, VIRTIO_SLOT_SIZE) {
            let resample = self.virtio_fs.mmio_write(off, size, val);
            self.gic.set_irq_level(VIRTIO_FS_IRQ, self.virtio_fs.irq_asserted());
            resample
        } else {
            false
        })
    }
}
