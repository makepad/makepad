// SPDX-License-Identifier: MIT OR Apache-2.0
//! A physical endpoint behind a private PCI root. The kernel alone addresses
//! hardware. Guest configuration, MSI-X targets and masks stay in this VMM.
#![forbid(unsafe_code)]

use super::*;
use crate::VmmError;
use makepad_os_core::hv::{HvPciInfo, HV_PCI_IRQ_BITS};
use makepad_os_core::pci::{PciBar, PCI_BAR_64BIT, PCI_BAR_PREFETCH, PCI_MAX_BARS};
use std::ops::Range;

/// The implementation owns the assignment until Drop and must stop DMA,
/// reset and detach the function before releasing it back to the host.
pub trait AssignedDevice: Send {
    fn info(&self) -> HvPciInfo;
    /// Change memory decode and bus mastering only. Failures stop the VM.
    fn command(&mut self, command: u16) -> Result<(), VmmError>;
    /// Atomically take signalled physical slots. No guest APIC vector or
    /// message address is ever sent to the physical interrupt controller.
    fn interrupts(&self) -> u32;
    /// An asynchronous failure wakes the device loop even without an IRQ.
    fn faulted(&self) -> bool;
}

pub(super) struct AssignedGpu {
    pub(super) device: Box<dyn AssignedDevice>,
    info: HvPciInfo,
    command: u16,
    probing: [bool; PCI_MAX_BARS],
    table: u64,
    pba: u64,
    msix: Msix<HV_PCI_IRQ_BITS>,
    failed: bool,
}

impl AssignedGpu {
    pub(super) fn new(device: Box<dyn AssignedDevice>, high: Range<u64>) -> Result<Self, VmmError> {
        let info = device.info();
        let d = &info.device;
        if info.disposition != 0 || info.token == 0 || info.vectors == 0 || info.vectors > u32::from(d.msix_table_size)
            || info.vectors as usize > HV_PCI_IRQ_BITS || assignment::layout(d, high).as_ref() != Ok(d) {
            return Err(VmmError::Layout("invalid assigned PCI resources"));
        }
        let table = d.bars[d.msix_table_bir as usize].phys + u64::from(d.msix_table_offset);
        let pba = d.bars[d.msix_pba_bir as usize].phys + u64::from(d.msix_pba_offset);
        Ok(Self { device, info, command: 0, probing: [false; PCI_MAX_BARS],
            table, pba, msix: Msix::default(), failed: false })
    }

    pub(super) fn window(&self) -> Option<Range<u64>> {
        let bars = self.info.device.bars.iter().filter(|b| b.flags & PCI_BAR_64BIT != 0);
        Some(bars.clone().map(|b| b.phys).min()?..bars.map(|b| b.phys + b.size).max()?)
    }

    /// The memory of every BAR. None of them moves.
    pub(super) fn bars(&self) -> impl Iterator<Item = Range<u64>> + '_ {
        self.info.device.bars.iter().filter(|b| b.size != 0).map(|b| b.phys..b.phys + b.size)
    }

    pub(super) fn faulted(&self) -> bool { self.failed || self.device.faulted() }

    fn bar(&self, i: usize) -> u32 {
        let bars = &self.info.device.bars;
        let (bar, high): (&PciBar, bool) = if i > 0 && bars[i - 1].flags & PCI_BAR_64BIT != 0 {
            (&bars[i - 1], true)
        } else {
            (&bars[i], false)
        };
        if bar.size == 0 { return 0; }
        let address = if self.probing[i] { !(bar.size - 1) } else { bar.phys };
        if high { return (address >> 32) as u32; }
        address as u32 | (u32::from(bar.flags & PCI_BAR_64BIT != 0) << 2)
            | (u32::from(bar.flags & PCI_BAR_PREFETCH != 0) << 3)
    }

    pub(super) fn config_dword(&self, reg: u32) -> u32 {
        if self.failed { return u32::MAX; }
        let d = &self.info.device;
        match reg & !3 {
            0 => u32::from(d.vendor_id) | u32::from(d.device_id) << 16,
            4 => 0x0010_0400 | u32::from(self.command),
            8 => u32::from_be_bytes([d.class, d.subclass, d.prog_if, d.rev_id]),
            0x10..=0x24 => self.bar((reg as usize - 0x10) / 4),
            0x2c => self.info.subsystem,
            0x34 => u32::from(assignment::MSIX_CAP),
            0x40 => 0x5011 | ((self.info.vectors - 1) | u32::from(self.msix.control)) << 16,
            0x44 => d.msix_table_offset | u32::from(d.msix_table_bir),
            0x48 => d.msix_pba_offset | u32::from(d.msix_pba_bir),
            0x50 => 0x0092_0010, // integrated endpoint, no guest reset or link controls
            _ => 0,
        }
    }

    pub(super) fn config_write(&mut self, reg: u32, size: u8, value: u32) {
        if self.failed || !matches!(size, 1 | 2 | 4) || reg % u32::from(size) != 0 { return; }
        match reg {
            4 => {
                let cmd = value as u16 & COMMAND_MASK;
                if cmd == self.command { return; }
                if self.device.command(cmd).is_err() {
                    self.failed = true;
                    self.command = 0;
                    return;
                }
                self.command = cmd;
            }
            // BARs are firmware-assigned. Support the sizing cycle but never
            // allow relocation to a RAM slot, ECAM, or another device.
            0x10..=0x24 if size == 4 => {
                self.probing[((reg - 0x10) / 4) as usize] = value & !15 == !15;
            }
            0x40..=0x43 if reg + u32::from(size) == 0x44 => {
                let control = (value << (8 * (reg - 0x40))) >> 16;
                self.msix.control = control as u16 & (MSIX_ENABLE | FUNCTION_MASK);
            }
            _ => {}
        }
    }

    fn offset(&self, gpa: u64, size: u8, base: u64, len: u64) -> Option<u64> {
        if self.command & MEMORY == 0 || !matches!(size, 4 | 8) || gpa % u64::from(size) != 0 { return None; }
        gpa.checked_sub(base).filter(|off| *off <= len - u64::from(size))
    }

    pub(super) fn read(&self, gpa: u64, size: u8) -> u64 {
        let word = if let Some(off) = self.offset(gpa, size, self.table, 16 * u64::from(self.info.vectors)) {
            self.msix.read_table(off, size)
        } else if let Some(off) = self.offset(gpa, size, self.pba, 8) {
            self.msix.read_pending(off, size)
        } else {
            return u64::MAX;
        };
        if size == 4 { u64::from(word as u32) } else { word }
    }

    pub(super) fn write(&mut self, gpa: u64, size: u8, value: u64) {
        if let Some(off) = self.offset(gpa, size, self.table, 16 * u64::from(self.info.vectors)) {
            self.msix.write_table(off, size, value);
        }
    }

    pub(super) fn take_msix(&mut self, messages: &mut Vec<ApicMessage>) {
        if self.failed { return; }
        let bits = self.device.interrupts() & (u32::MAX >> (u32::BITS - self.info.vectors));
        self.msix.pending |= u64::from(bits);
        if self.msix.pending != 0 {
            messages.extend(self.msix.take(self.command & BUS_MASTER != 0).into_iter().flatten());
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::boot_linux::{tests::bzimage, ACPI_DSDT_GPA};
    use crate::machine::{LinuxDevices, LinuxMachine, LinuxVmConfig, VcpuStep};
    use crate::MockHypervisor;
    use makepad_os_core::pci::{PciDeviceDesc, PCI_CLASS_DISPLAY};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    #[derive(Default)]
    pub(crate) struct Hardware {
        pending: AtomicU32,
        command: AtomicU32,
        released: AtomicBool,
        fail: AtomicBool,
    }

    pub(crate) struct Card(Arc<Hardware>, HvPciInfo);

    impl AssignedDevice for Card {
        fn info(&self) -> HvPciInfo { self.1 }
        fn command(&mut self, command: u16) -> Result<(), VmmError> {
            assert_eq!(command & !COMMAND_MASK, 0);
            if self.0.fail.load(Ordering::Acquire) { return Err(VmmError::Hv(-5)); }
            self.0.command.store(u32::from(command), Ordering::Release);
            Ok(())
        }
        fn interrupts(&self) -> u32 { self.0.pending.swap(0, Ordering::AcqRel) }
        fn faulted(&self) -> bool { self.0.fail.load(Ordering::Acquire) }
    }

    impl Drop for Card {
        fn drop(&mut self) {
            assert!(!self.0.released.swap(true, Ordering::AcqRel));
        }
    }

    const BDF: u64 = 1 << 15;
    const TABLE: u64 = PCI_WINDOW.start + 0x2000;
    const PBA: u64 = PCI_WINDOW.start + 0x3000;
    const HIGH: Range<u64> = 8 << 30..1 << 48;

    pub(crate) fn card(hw: &Arc<Hardware>) -> Box<Card> {
        card_with(hw, 1 << 24)
    }

    /// A card with a 32-bit BAR of `low` bytes, which goes to the start of the window.
    pub(crate) fn card_with(hw: &Arc<Hardware>, low: u64) -> Box<Card> {
        let mut d = PciDeviceDesc {
            vendor_id: 0x1234, device_id: 0x5678, class: PCI_CLASS_DISPLAY,
            msix_cap: 0x80, msix_table_offset: 0x2000, msix_pba_offset: 0x3000, msix_table_size: 128,
            ..Default::default()
        };
        d.bars[0] = PciBar { phys: 1 << 28, size: low, ..Default::default() };
        d.bars[1] = PciBar { phys: 16 << 30, size: 8 << 30, flags: PCI_BAR_64BIT | PCI_BAR_PREFETCH, ..Default::default() };
        Box::new(Card(hw.clone(), HvPciInfo {
            index: 4, subsystem: 0xabcd_1234, token: 9, vectors: 2,
            device: assignment::layout(&d, HIGH).unwrap(), ..Default::default()
        }))
    }

    #[test]
    fn assigned_gpu_uses_private_boot_apertures_and_cannot_be_snapshotted() {
        let hw = Arc::new(Hardware::default());
        let mut hv = MockHypervisor::new(2);
        hv.assigned = Some(card(&hw));
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, vcpu_count: 2, ..Default::default() };
        let mut m = LinuxMachine::new(&mut hv, &cfg, &bzimage(4096), None, LinuxDevices::default()).unwrap();
        assert_eq!(m.pci.ecam_read(BDF, 4), 0x5678_1234);
        assert!(m.gpu_mapper(&mut hv).is_err());
        let mut dsdt = vec![0; m.mem.read_u32(ACPI_DSDT_GPA + 4).unwrap() as usize];
        m.mem.read_bytes(ACPI_DSDT_GPA, &mut dsdt).unwrap();
        let bar = dsdt.windows(46).find(|s| s[..6] == [0x8a, 43, 0, 0, 12, 7]).unwrap();
        assert_eq!(&bar[14..22], &HIGH.start.to_le_bytes());
        assert_eq!(&bar[38..46], &(8u64 << 30).to_le_bytes());
        assert_eq!(m.pci.ecam_read(BDF + 0x10, 4), PCI_WINDOW.start);
        for at in [0x10, 0x14, 0x18] { m.pci.ecam_write(BDF + at, 4, u64::MAX); }
        assert_eq!(m.pci.ecam_read(BDF + 0x10, 4), 0xff00_0000);
        assert_eq!(m.pci.ecam_read(BDF + 0x14, 4), 12);
        assert_eq!(m.pci.ecam_read(BDF + 0x18, 4), 0xffff_fffe);
        for at in [0x10, 0x14, 0x18] { m.pci.ecam_write(BDF + at, 4, 0x1000); }
        assert_eq!(m.pci.ecam_read(BDF + 0x10, 4), PCI_WINDOW.start);
        assert_eq!(m.pci.ecam_read(BDF + 0x14, 4), 12);
        assert_eq!(m.pci.ecam_read(BDF + 0x18, 4), 2);
        let (bus, mut cpus) = m.into_smp(&mut hv).unwrap();
        bus.quiesce();
        assert!(matches!(bus.save_state(&mut cpus, 0), Err(VmmError::Snapshot(SnapError::Busy))));
        bus.join_io();
        assert!(matches!(bus.save_state(&mut cpus, 0), Err(VmmError::Snapshot(SnapError::Busy))));
        drop(bus);
        assert!(!hw.released.load(Ordering::Acquire));
        drop(cpus);
        assert!(hw.released.load(Ordering::Acquire));
    }

    #[test]
    fn failed_irq_source_wakes_a_parked_cpu_and_owner_releases_the_card() {
        use std::{sync::mpsc::channel, time::Duration};
        let hw = Arc::new(Hardware::default());
        let mut hv = MockHypervisor::new(1);
        hv.assigned = Some(card(&hw));
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, ..Default::default() };
        let machine = LinuxMachine::new(&mut hv, &cfg, &bzimage(4096), None, LinuxDevices::default()).unwrap();
        let (bus, mut cpus) = machine.into_smp(&mut hv).unwrap();
        let mut cpu = cpus.pop().unwrap();
        let (tx, rx) = channel();
        let worker = std::thread::spawn(move || {
            assert!(matches!(cpu.run_once(|| 0).unwrap(), VcpuStep::Halted { .. }));
            tx.send(()).unwrap();
            cpu.wait();
            assert_eq!(cpu.run_active(|| 1).unwrap(), None);
            tx.send(()).unwrap();
        });
        rx.recv_timeout(Duration::from_secs(1)).unwrap();
        hw.fail.store(true, Ordering::Release);
        bus.notifier().notify();
        assert!(bus.notifier().wait(Duration::ZERO));
        bus.poll_devices();
        assert!(bus.stopped());
        rx.recv_timeout(Duration::from_secs(1)).unwrap();
        worker.join().unwrap();
        let guard = bus.clone();
        assert!(!hw.released.load(Ordering::Acquire));
        bus.join_io();
        assert!(hw.released.load(Ordering::Acquire), "the stop guard still holds the bus");
        guard.join_io();
    }

    #[test]
    fn assigned_vector_delivery_uses_guest_masks_and_never_relays_guest_addresses() {
        let hw = Arc::new(Hardware::default());
        let mut pci = PciHost::new();
        pci.assign(card(&hw), HIGH).unwrap();
        assert_eq!(pci.ecam_read(BDF + 0x42, 2), 1);
        assert_eq!(pci.mmio_read(TABLE, 8), u64::MAX);
        pci.pio_write(PCI_CONFIG_ADDRESS, 4, 0x8000_0804);
        pci.pio_write(PCI_CONFIG_DATA, 2, 0xffff);
        assert_eq!(hw.command.load(Ordering::Acquire), 6);
        for (off, value) in [(0, 0xfee0_1000), (8, 0x5c), (16, 0x8000_0000), (24, 0x60)] {
            pci.mmio_write(TABLE + off, 4, value);
        }
        pci.ecam_write(BDF + 0x42, 2, 0x8000);
        hw.pending.store(u32::MAX, Ordering::Release);
        assert!(pci.take_msix().is_empty());
        assert_eq!(pci.mmio_read(PBA, 8), 3);
        pci.mmio_write(PBA, 8, 0);
        pci.mmio_write(TABLE + 32, 8, 0xfee0_0000);
        assert_eq!(pci.mmio_read(TABLE + 32, 8), u64::MAX);
        assert_eq!(pci.mmio_read(PBA, 8), 3);
        pci.ecam_write(BDF + 0x43, 1, 0xc0);
        pci.mmio_write(TABLE + 12, 4, 0);
        pci.mmio_write(TABLE + 28, 4, 0);
        assert!(pci.take_msix().is_empty());
        pci.ecam_write(BDF + 0x43, 1, 0x80);
        let msgs = pci.take_msix();
        assert_eq!(msgs.len(), 1);
        assert_eq!((msgs[0].dest, msgs[0].vector), (1, 0x5c));
        assert_eq!(pci.mmio_read(PBA, 8), 0);
        assert!(pci.take_msix().is_empty());
        pci.ecam_write(BDF + 4, 1, 2);
        hw.pending.store(1, Ordering::Release);
        assert!(pci.take_msix().is_empty());
        pci.ecam_write(BDF + 4, 2, 6);
        assert_eq!(pci.take_msix().len(), 1);
        hw.fail.store(true, Ordering::Release);
        pci.ecam_write(BDF + 4, 2, 0);
        assert_eq!(pci.ecam_read(BDF, 4), u64::from(u32::MAX));
        assert_eq!(pci.mmio_read(TABLE, 4), u64::MAX);
        hw.pending.store(3, Ordering::Release);
        assert!(pci.take_msix().is_empty());
    }

    #[test]
    fn invalid_assignment_never_publishes_a_function() {
        for mutate in [
            (|info: &mut HvPciInfo| info.token = 0) as fn(&mut HvPciInfo),
            |info| info.disposition = 1, |info| info.vectors = 0, |info| info.vectors = u32::BITS + 1,
            |info| info.device.bars[0].phys = 0x1000,
            |info| info.device.msix_pba_offset = 0x2000,
            |info| info.device.msix_table_bir = 6,
        ] {
            let hw = Arc::new(Hardware::default());
            let mut pci = PciHost::new();
            let mut dev = card(&hw);
            mutate(&mut dev.1);
            assert!(pci.assign(dev, HIGH).is_err());
            assert_eq!(pci.ecam_read(BDF, 4), u64::from(u32::MAX));
            assert!(hw.released.load(Ordering::Acquire));
        }
    }
}
