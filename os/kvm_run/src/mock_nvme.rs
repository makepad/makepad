//! The mock NVMe SSD of the `makepad-kvm` monitor (`--mock-nvme <image>`), as the kernel's
//! NVMe driver sees one on the PCIe bus: a function of class `01:08:02` at 00:03.0 with a
//! 64-bit BAR0 (the controller registers, the doorbells and the MSI-X table), one namespace
//! on a disk image, an admin queue pair and up to four I/O queue pairs.
//!
//! It is also the bare-metal gate's witness that MakepadOS shares an SSD safely. The image is
//! examined when the monitor starts, exactly as the kernel examines the namespace
//! (`gpt::examine`), and from then on the device keeps three counts that must stay zero:
//!
//! - `forbidden_opcodes`: a command outside Identify, Set/Get Features, Create/Delete queue,
//!   Read, Write and Flush reached a doorbell (Format NVM, Sanitize, Dataset Management,
//!   Write Zeroes, Write Uncorrectable, firmware and namespace management, ...). It is
//!   answered Invalid Opcode and does nothing.
//! - `writes_outside_store`: a Write named an LBA outside the one MakepadOS partition (or
//!   any LBA of a disk without one). It is refused and changes nothing.
//! - `dma_writes_while_off`: the device wrote guest memory while it was disabled or could not
//!   master the bus.
//!
//! Every LBA ever written is recorded (`written`); the monitor prints the counts and the
//! written range when it ends, and a non-zero count fails the run.
//!
//! The model (`PciFunction`, `MockNvme`) is plain data and runs on any host, where its tests
//! drive it with the kernel's driver logic (`makepad_os_core::nvme`). `MockSsd` puts it behind
//! a lock in the monitor, on the image file, and raises its messages with `KVM_SIGNAL_MSI`.
//! The namespace reports 18 LBA formats with the current one last (index 17), so the
//! driver's decode of the format index's high bits runs on every boot.
//!
//! What it leaves out: more than one namespace, metadata and protection information,
//! asynchronous events, aborts, SGLs, and the INTx and plain-MSI interrupts.

// On a host that cannot run the monitor only the tests use the model.
#![cfg_attr(not(all(target_os = "linux", target_arch = "x86_64")), allow(dead_code))]

use crate::mock_r8125::{GuestMem, MsiSink};
use makepad_os_core::gpt::{self, GptRefusal, LbaRead, NsGeometry};
use makepad_os_core::hal::HalError;
use makepad_os_core::nvme::{
    reg, ADMIN_CREATE_CQ, ADMIN_CREATE_SQ, ADMIN_IDENTIFY, ADMIN_SET_FEATURES, CC_EN, CC_SHN_MASK, CQE_LEN, CSTS_RDY, CSTS_SHST_COMPLETE, CSTS_SHST_MASK, FEATURE_QUEUE_COUNT, IDENTIFY_CNS_ACTIVE_LIST, IDENTIFY_CNS_CONTROLLER,
    IDENTIFY_CNS_NAMESPACE, NVM_FLUSH, NVM_READ, NVM_WRITE, PAGE_SIZE, SQE_LEN,
};
use makepad_os_core::pci::{MSIX_CTRL_ENABLE, MSIX_CTRL_FUNCTION_MASK, MSIX_ENTRY_CTRL_MASKED, MSIX_ENTRY_LEN, PCI_CMD_BUS_MASTER, PCI_CMD_INTX_DISABLE, PCI_CMD_MEM_SPACE};
use makepad_os_core::virtio::SectorBackend;
use std::collections::BTreeMap;

/// Where the SSD sits: bus 0, device 3, function 0.
pub const DEVFN: (u8, u8, u8) = (0, 3, 0);
pub const BAR0_PHYS: u64 = 0xC802_0000;
pub const BAR0_LEN: u64 = 0x4000;
/// The MSI-X table's offset in BAR0; its pending bits follow at `MSIX_PBA_OFFSET` more.
const MSIX_AT: u32 = 0x2000;

// ---- a PCI function with one 64-bit memory BAR and MSI-X ------------------------------------

/// Messages a function of the monitor's mocks has.
pub const MSIX_ENTRIES: usize = 8;
/// The pending bits' offset from the table's start.
pub const MSIX_PBA_OFFSET: u32 = 0x800;
pub const CAP_MSIX: u32 = 0x40;
const CFG_STATUS_CAP_LIST: u32 = 1 << 20;

/// The PCI side of a mock device: its identity, the command register, BAR0 (64-bit memory)
/// and an MSI-X capability whose table and pending bits lie in BAR0.
pub struct PciFunction {
    id: u32,
    class_rev: u32,
    bar0_boot: u64,
    bar0_len: u64,
    msix_at: u32,
    command: u16,
    bar0: [u32; 2],
    msix_ctrl: u16,
    msix: [[u32; 4]; MSIX_ENTRIES],
    /// Bit n: message n is owed, it was raised while it could not be delivered.
    pending: u32,
    /// Interrupt messages delivered.
    pub msis: u64,
}

impl PciFunction {
    /// The function as a firmware leaves it: BAR0 assigned at `bar0_phys`, nothing enabled.
    pub fn new(id: u32, class_rev: u32, bar0_phys: u64, bar0_len: u64, msix_at: u32) -> Self {
        let bar0 = [bar0_phys as u32 | 4, (bar0_phys >> 32) as u32];
        Self { id, class_rev, bar0_boot: bar0_phys, bar0_len, msix_at, command: 0, bar0, msix_ctrl: 0, msix: [[0, 0, 0, MSIX_ENTRY_CTRL_MASKED]; MSIX_ENTRIES], pending: 0, msis: 0 }
    }

    pub fn cfg_read32(&self, off: u16) -> u32 {
        match u32::from(off & 0xFFC) {
            0x00 | 0x2C => self.id,
            0x04 => u32::from(self.command) | CFG_STATUS_CAP_LIST,
            0x08 => self.class_rev,
            0x10 => self.bar0[0],
            0x14 => self.bar0[1],
            0x34 => CAP_MSIX,
            0x3C => 0x0000_01FF, // pin A, routed to no line
            CAP_MSIX => 0x0011 | u32::from(self.msix_ctrl | (MSIX_ENTRIES as u16 - 1)) << 16,
            0x44 => self.msix_at,                    // the table: BAR0
            0x48 => self.msix_at + MSIX_PBA_OFFSET, // the pending bits: BAR0
            _ => 0,
        }
    }

    pub fn cfg_write32(&mut self, off: u16, value: u32, irq: &impl MsiSink) {
        match u32::from(off & 0xFFC) {
            0x04 => self.command = value as u16 & (PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER | PCI_CMD_INTX_DISABLE),
            0x10 => self.bar0[0] = (value & !(self.bar0_len as u32 - 1)) | 4,
            0x14 => self.bar0[1] = value,
            CAP_MSIX => self.msix_ctrl = (value >> 16) as u16 & (MSIX_CTRL_ENABLE | MSIX_CTRL_FUNCTION_MASK),
            _ => {}
        }
        self.flush(irq);
    }

    pub fn mem_decoded(&self) -> bool {
        self.command & PCI_CMD_MEM_SPACE != 0
    }

    pub fn bus_master(&self) -> bool {
        self.command & PCI_CMD_BUS_MASTER != 0
    }

    /// BAR0 still holds the address the monitor routes: the guest did not move it.
    pub fn bar0_in_place(&self) -> bool {
        u64::from(self.bar0[0] & !0xF) | u64::from(self.bar0[1]) << 32 == self.bar0_boot
    }

    /// A 32-bit access at `off` of BAR0 if it lies in the MSI-X table or the pending bits
    /// (`write`: the value to store). `None`: `off` is the device's own.
    pub fn msix_access(&mut self, off: u32, write: Option<u32>, irq: &impl MsiSink) -> Option<u32> {
        let at = off.checked_sub(self.msix_at).filter(|&at| at < MSIX_PBA_OFFSET + 8)?;
        let (entry, word) = ((at / MSIX_ENTRY_LEN) as usize, (at % MSIX_ENTRY_LEN) as usize / 4);
        match write {
            Some(value) if entry < MSIX_ENTRIES => {
                self.msix[entry][word] = if word == 3 { value & MSIX_ENTRY_CTRL_MASKED } else { value };
                self.flush(irq);
                Some(0)
            }
            Some(_) => Some(0),
            None if entry < MSIX_ENTRIES => Some(self.msix[entry][word]),
            None if at & !3 == MSIX_PBA_OFFSET => Some(self.pending),
            None => Some(0),
        }
    }

    /// Raises message `entry`: delivered now, or owed until nothing masks it.
    pub fn raise(&mut self, entry: usize, irq: &impl MsiSink) {
        if entry < MSIX_ENTRIES {
            self.pending |= 1 << entry;
            self.flush(irq);
        }
    }

    /// Forgets the messages that are owed (the device was reset).
    pub fn clear_pending(&mut self) {
        self.pending = 0;
    }

    fn flush(&mut self, irq: &impl MsiSink) {
        if !self.bus_master() || self.msix_ctrl & MSIX_CTRL_ENABLE == 0 || self.msix_ctrl & MSIX_CTRL_FUNCTION_MASK != 0 {
            return;
        }
        for entry in 0..MSIX_ENTRIES {
            let [addr_lo, addr_hi, data, ctrl] = self.msix[entry];
            if self.pending & 1 << entry != 0 && ctrl & MSIX_ENTRY_CTRL_MASKED == 0 {
                self.pending &= !(1 << entry);
                self.msis += 1;
                irq.msi(u64::from(addr_lo) | u64::from(addr_hi) << 32, data);
            }
        }
    }
}

/// A guest access of `data.len()` (at most 8) bytes at `at`, through 32-bit register accesses
/// (`rw(reg, None)` reads, `rw(reg, Some(v))` writes): a write narrower than the dwords it
/// touches merges into what they hold.
pub fn access_dwords(at: u64, data: &mut [u8], is_write: bool, mut rw: impl FnMut(u64, Option<u32>) -> u32) {
    let len = data.len().min(8);
    let first = at & !3;
    let dwords = (at + len as u64).div_ceil(4) - first / 4;
    let skip = (at - first) as usize;
    let mut bytes = [0u8; 16];
    if !is_write || skip != 0 || len % 4 != 0 {
        for k in 0..dwords {
            bytes[4 * k as usize..][..4].copy_from_slice(&rw(first + 4 * k, None).to_le_bytes());
        }
    }
    if !is_write {
        data[..len].copy_from_slice(&bytes[skip..skip + len]);
        return;
    }
    bytes[skip..skip + len].copy_from_slice(&data[..len]);
    for k in 0..dwords {
        let b = &bytes[4 * k as usize..];
        rw(first + 4 * k, Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]])));
    }
}

// ---- the controller ---------------------------------------------------------------------------

const CFG_ID: u32 = 0x0010_1B36;
const CFG_CLASS_REV: u32 = 0x0108_0202;
/// I/O queue pairs the controller grants (queue ids 1..=4).
const IO_QUEUES: usize = 4;
const QUEUE_ENTRIES_MAX: u32 = 1024;
/// MQES 1023, contiguous queues required, TO 6 (3 s), DSTRD 0, the NVM command set.
const CAP_VALUE: u64 = (QUEUE_ENTRIES_MAX as u64 - 1) | 1 << 16 | 6 << 24 | 1 << 37;
const VS_VALUE: u32 = 0x0001_0400;
/// The largest transfer: 4 KiB << 5.
const MDTS: u8 = 5;
/// LBA formats the namespace reports; the current one is the last.
const LBA_FORMATS: usize = 18;

const ADMIN_DELETE_SQ: u8 = 0x00;
const ADMIN_DELETE_CQ: u8 = 0x04;
const ADMIN_GET_FEATURES: u8 = 0x0A;

/// Generic command status codes, then command-specific ones (status code type 1).
const SC_INVALID_OPCODE: u16 = 0x01;
const SC_INVALID_FIELD: u16 = 0x02;
const SC_DATA_TRANSFER: u16 = 0x04;
const SC_INVALID_NAMESPACE: u16 = 0x0B;
const SC_COMMAND_SEQUENCE: u16 = 0x0C;
const SC_LBA_OUT_OF_RANGE: u16 = 0x80;
const SC_CQ_INVALID: u16 = 0x100;
const SC_INVALID_QUEUE_ID: u16 = 0x101;
const SC_INVALID_QUEUE_SIZE: u16 = 0x102;
const SC_INVALID_VECTOR: u16 = 0x108;
const SC_INVALID_QUEUE_DELETION: u16 = 0x10C;
const SC_WRITE_TO_READ_ONLY_RANGE: u16 = 0x182;

#[derive(Clone, Copy, Default)]
struct Sq {
    base: u64,
    entries: u32,
    head: u32,
    tail: u32,
    cq: usize,
    live: bool,
}

#[derive(Clone, Copy, Default)]
struct Cq {
    base: u64,
    entries: u32,
    /// Where the driver is (its head doorbell).
    head: u32,
    tail: u32,
    phase: bool,
    vector: usize,
    interrupts: bool,
    live: bool,
}

/// What the device did, for the monitor's last line and the gate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Commands taken off a submission queue.
    pub commands: u64,
    pub reads: u64,
    pub writes: u64,
    pub flushes: u64,
    /// Times the controller was enabled, and cleanly shut down (`CC.SHN`).
    pub enables: u64,
    pub shutdowns: u64,
    /// Commands outside the allowlist that reached a doorbell, and the last of them
    /// (`admin`, opcode).
    pub forbidden_opcodes: u64,
    pub forbidden_last: Option<(bool, u8)>,
    /// Writes that named an LBA outside the MakepadOS partition: refused.
    pub writes_outside_store: u64,
    /// Writes into guest memory (read data, identify pages, completions), and those of them
    /// made while the controller was disabled or the function could not master the bus.
    pub dma_writes: u64,
    pub dma_writes_while_off: u64,
    /// Commands taken off each I/O queue.
    pub io_commands: [u64; IO_QUEUES],
}

/// The LBAs of the image the kernel may write: what `gpt::examine` grants for it, `None` for
/// a disk without exactly one trustworthy MakepadOS partition.
pub fn store_window<D: SectorBackend>(disk: &mut D, lba_shift: u8) -> Result<(u64, u64), GptRefusal> {
    struct Lbas<'a, D>(&'a mut D, u8);
    impl<D: SectorBackend> LbaRead for Lbas<'_, D> {
        fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
            if self.0.read_at(lba << self.1, buf) {
                Ok(())
            } else {
                Err(HalError::Io)
            }
        }
    }
    let geometry = NsGeometry { lba_count: disk.len_bytes() >> lba_shift, lba_shift };
    let mut scratch = vec![0u8; 2 << lba_shift];
    let window = gpt::examine(&mut Lbas(disk, lba_shift), &geometry, &mut scratch)?;
    Ok((window.first_lba(), window.last_lba()))
}

/// The LBA size of an image: the one for which LBA 1 holds a GPT header; 512 B without one.
pub fn image_lba_shift<D: SectorBackend>(disk: &mut D) -> u8 {
    let mut signature = [0u8; 8];
    if disk.read_at(4096, &mut signature) && &signature == b"EFI PART" && !(disk.read_at(512, &mut signature) && &signature == b"EFI PART") {
        12
    } else {
        9
    }
}

pub struct MockNvme<D: SectorBackend> {
    pub pci: PciFunction,
    disk: D,
    lba_shift: u8,
    lbas: u64,
    /// The first and last LBA a Write may name.
    store: Option<(u64, u64)>,
    cc: u32,
    csts: u32,
    aqa: u32,
    asq: u64,
    acq: u64,
    sqs: [Sq; IO_QUEUES + 1],
    cqs: [Cq; IO_QUEUES + 1],
    /// I/O queue pairs the controller grants when asked for as many, `IO_QUEUES` at most, and
    /// those it allocated since it was enabled.
    grant: usize,
    allocated: usize,
    /// Every LBA ever written, as disjoint ranges: first LBA -> last LBA.
    written: BTreeMap<u64, u64>,
    pub stats: Stats,
}

impl<D: SectorBackend> MockNvme<D> {
    /// The controller after power-on, on `disk` with LBAs of `1 << lba_shift` bytes. `store`
    /// is the LBA range writes may go to (`store_window`).
    pub fn new(disk: D, lba_shift: u8, store: Option<(u64, u64)>) -> Self {
        let lbas = disk.len_bytes() >> lba_shift;
        Self {
            pci: PciFunction::new(CFG_ID, CFG_CLASS_REV, BAR0_PHYS, BAR0_LEN, MSIX_AT),
            disk,
            lba_shift,
            lbas,
            store,
            cc: 0,
            csts: 0,
            aqa: 0,
            asq: 0,
            acq: 0,
            sqs: [Sq::default(); IO_QUEUES + 1],
            cqs: [Cq::default(); IO_QUEUES + 1],
            grant: IO_QUEUES,
            allocated: IO_QUEUES,
            written: BTreeMap::new(),
            stats: Stats::default(),
        }
    }

    pub fn store(&self) -> Option<(u64, u64)> {
        self.store
    }

    /// How many distinct LBAs were ever written, with the lowest and the highest of them.
    pub fn written(&self) -> (u64, Option<(u64, u64)>) {
        let count = self.written.iter().map(|(first, last)| last - first + 1).sum();
        let span = self.written.first_key_value().zip(self.written.last_key_value()).map(|((&first, _), (_, &last))| (first, last));
        (count, span)
    }

    /// The safety counts that must stay zero.
    pub fn violations(&self) -> u64 {
        self.stats.forbidden_opcodes + self.stats.writes_outside_store + self.stats.dma_writes_while_off
    }

    #[cfg(test)]
    fn disk_mut(&mut self) -> &mut D {
        &mut self.disk
    }

    fn enabled(&self) -> bool {
        self.cc & CC_EN != 0 && self.csts & CSTS_RDY != 0
    }

    fn record_written(&mut self, first: u64, last: u64) {
        let (mut first, mut last) = (first, last);
        // Ranges that touch or overlap the new one melt into it.
        let near: Vec<u64> = self.written.range(..=last.saturating_add(1)).rev().take_while(|(_, &end)| end.saturating_add(1) >= first).map(|(&start, _)| start).collect();
        for start in near {
            if let Some(end) = self.written.remove(&start) {
                first = first.min(start);
                last = last.max(end);
            }
        }
        self.written.insert(first, last);
    }

    // ---- BAR0 -----------------------------------------------------------------------------------

    /// A guest read of `data.len()` (at most 8) bytes at `off` of BAR0.
    pub fn bar0_read(&mut self, off: u32, data: &mut [u8], irq: &impl MsiSink) {
        if !self.pci.mem_decoded() {
            data.fill(0xFF);
            return;
        }
        access_dwords(u64::from(off), data, false, |at, _| self.read32(at as u32, irq));
    }

    /// A guest write of `data.len()` (at most 8) bytes at `off` of BAR0.
    pub fn bar0_write(&mut self, off: u32, data: &[u8], mem: &impl GuestMem, irq: &impl MsiSink) {
        if !self.pci.mem_decoded() {
            return;
        }
        let mut bytes = [0u8; 8];
        let len = data.len().min(8);
        bytes[..len].copy_from_slice(&data[..len]);
        access_dwords(u64::from(off), &mut bytes[..len], true, |at, value| match value {
            None => self.read32(at as u32, irq),
            Some(v) => {
                self.write32(at as u32, v, mem, irq);
                0
            }
        });
    }

    fn read32(&mut self, off: u32, irq: &impl MsiSink) -> u32 {
        if let Some(value) = self.pci.msix_access(off, None, irq) {
            return value;
        }
        match off {
            reg::CAP => CAP_VALUE as u32,
            0x04 => (CAP_VALUE >> 32) as u32,
            reg::VS => VS_VALUE,
            reg::CC => self.cc,
            reg::CSTS => self.csts,
            reg::AQA => self.aqa,
            reg::ASQ => self.asq as u32,
            0x2C => (self.asq >> 32) as u32,
            reg::ACQ => self.acq as u32,
            0x34 => (self.acq >> 32) as u32,
            _ => 0, // the interrupt mask registers (unused with MSI-X) and the doorbells
        }
    }

    fn write32(&mut self, off: u32, value: u32, mem: &impl GuestMem, irq: &impl MsiSink) {
        if self.pci.msix_access(off, Some(value), irq).is_some() {
            return;
        }
        match off {
            reg::CC => self.write_cc(value),
            reg::AQA => self.aqa = value,
            reg::ASQ => self.asq = (self.asq & !0xFFFF_FFFF) | u64::from(value),
            0x2C => self.asq = (self.asq & 0xFFFF_FFFF) | u64::from(value) << 32,
            reg::ACQ => self.acq = (self.acq & !0xFFFF_FFFF) | u64::from(value),
            0x34 => self.acq = (self.acq & 0xFFFF_FFFF) | u64::from(value) << 32,
            reg::DOORBELLS.. if off < reg::DOORBELLS + 8 * (IO_QUEUES as u32 + 1) => {
                let (queue, is_cq) = (((off - reg::DOORBELLS) / 8) as usize, off & 4 != 0);
                if !self.enabled() {
                    return;
                }
                if is_cq {
                    if self.cqs[queue].live && value < self.cqs[queue].entries {
                        self.cqs[queue].head = value;
                    }
                } else if self.sqs[queue].live && value < self.sqs[queue].entries {
                    self.sqs[queue].tail = value;
                }
                self.run(mem, irq);
            }
            _ => {}
        }
    }

    fn write_cc(&mut self, value: u32) {
        let was = self.cc;
        self.cc = value;
        if was & CC_EN == 0 && value & CC_EN != 0 {
            // Enabled: the admin queues are where the registers say.
            self.stats.enables += 1;
            self.allocated = self.grant;
            self.sqs = [Sq::default(); IO_QUEUES + 1];
            self.cqs = [Cq::default(); IO_QUEUES + 1];
            self.sqs[0] = Sq { base: self.asq & !0xFFF, entries: (self.aqa & 0xFFF) + 1, head: 0, tail: 0, cq: 0, live: true };
            self.cqs[0] = Cq { base: self.acq & !0xFFF, entries: ((self.aqa >> 16) & 0xFFF) + 1, head: 0, tail: 0, phase: true, vector: 0, interrupts: true, live: true };
            self.csts = CSTS_RDY;
        } else if was & CC_EN != 0 && value & CC_EN == 0 {
            // Disabled: every queue is gone, nothing is owed, nothing of the guest's is kept.
            self.sqs = [Sq::default(); IO_QUEUES + 1];
            self.cqs = [Cq::default(); IO_QUEUES + 1];
            self.csts = 0;
            self.pci.clear_pending();
        }
        if value & CC_EN != 0 && value & CC_SHN_MASK != 0 && was & CC_SHN_MASK == 0 {
            self.stats.shutdowns += 1;
            self.disk.flush();
            self.csts = (self.csts & !CSTS_SHST_MASK) | CSTS_SHST_COMPLETE;
        }
    }

    // ---- guest memory -----------------------------------------------------------------------------

    fn dma_read(&self, mem: &impl GuestMem, gpa: u64, bytes: &mut [u8]) -> bool {
        self.pci.bus_master() && mem.read(gpa, bytes)
    }

    /// One write into guest memory, counted; and counted apart when the device could not
    /// have made it.
    fn dma_write(&mut self, mem: &impl GuestMem, gpa: u64, bytes: &[u8]) -> bool {
        self.stats.dma_writes += 1;
        if !self.enabled() || !self.pci.bus_master() {
            self.stats.dma_writes_while_off += 1;
        }
        mem.write(gpa, bytes)
    }

    /// The memory of a transfer of `len` bytes: PRP1 (which may start inside a page), then
    /// PRP2 as the second page or as a list of pages, a full list's last entry naming the
    /// next list. `None`: an entry that is not page-aligned, or a list that cannot be read.
    fn prp_spans(&self, mem: &impl GuestMem, prp1: u64, prp2: u64, len: usize) -> Option<Vec<(u64, usize)>> {
        let page = PAGE_SIZE as u64;
        let first = len.min((page - prp1 % page) as usize);
        let mut spans = vec![(prp1, first)];
        let mut left = len - first;
        if left == 0 {
            return Some(spans);
        }
        if left <= PAGE_SIZE {
            (prp2 % page == 0).then(|| spans.push((prp2, left)))?;
            return Some(spans);
        }
        let (mut list, mut index) = (prp2 & !(page - 1), (prp2 % page) / 8);
        if prp2 % 8 != 0 {
            return None;
        }
        while left != 0 {
            let mut entry = [0u8; 8];
            self.dma_read(mem, list + index * 8, &mut entry).then_some(())?;
            let entry = u64::from_le_bytes(entry);
            if entry % page != 0 {
                return None;
            }
            if index == page / 8 - 1 && left > PAGE_SIZE {
                (list, index) = (entry, 0);
                continue;
            }
            let piece = left.min(PAGE_SIZE);
            spans.push((entry, piece));
            left -= piece;
            index += 1;
        }
        Some(spans)
    }

    // ---- commands ---------------------------------------------------------------------------------

    /// Takes every command the driver handed over whose completion queue has room.
    fn run(&mut self, mem: &impl GuestMem, irq: &impl MsiSink) {
        for q in 0..=IO_QUEUES {
            while self.enabled() && self.sqs[q].live && self.sqs[q].head != self.sqs[q].tail {
                let (sq, cq) = (self.sqs[q], self.cqs[self.sqs[q].cq]);
                if !cq.live || (cq.tail + 1) % cq.entries == cq.head {
                    break; // the completion queue is full: the command waits for the driver
                }
                let mut raw = [0u8; SQE_LEN];
                if !self.dma_read(mem, sq.base + u64::from(sq.head) * SQE_LEN as u64, &mut raw) {
                    return; // no bus mastering, or the queue is not in RAM: nothing is taken
                }
                let sqe: [u32; 16] = core::array::from_fn(|i| u32::from_le_bytes([raw[4 * i], raw[4 * i + 1], raw[4 * i + 2], raw[4 * i + 3]]));
                self.sqs[q].head = (sq.head + 1) % sq.entries;
                self.stats.commands += 1;
                if q != 0 {
                    self.stats.io_commands[q - 1] += 1;
                }
                let (dw0, status) = if q == 0 { self.admin(mem, &sqe) } else { self.io(mem, &sqe) };
                self.complete(mem, irq, q, (sqe[0] >> 16) as u16, dw0, status);
            }
        }
    }

    fn complete(&mut self, mem: &impl GuestMem, irq: &impl MsiSink, q: usize, cid: u16, dw0: u32, status: u16) {
        let cq_index = self.sqs[q].cq;
        let cq = self.cqs[cq_index];
        let at = cq.base + u64::from(cq.tail) * CQE_LEN as u64;
        let mut head = [0u8; 12];
        head[0..4].copy_from_slice(&dw0.to_le_bytes());
        head[8..12].copy_from_slice(&(self.sqs[q].head | (q as u32) << 16).to_le_bytes());
        // The word with the phase bit, which hands the entry to the driver, goes last.
        let last = u32::from(cid) | u32::from(cq.phase) << 16 | u32::from(status) << 17;
        if !self.dma_write(mem, at, &head) || !self.dma_write(mem, at + 12, &last.to_le_bytes()) {
            return;
        }
        let cq = &mut self.cqs[cq_index];
        cq.tail += 1;
        if cq.tail == cq.entries {
            cq.tail = 0;
            cq.phase = !cq.phase;
        }
        if cq.interrupts {
            let vector = cq.vector;
            self.pci.raise(vector, irq);
        }
    }

    fn forbidden(&mut self, admin: bool, opcode: u8) -> (u32, u16) {
        self.stats.forbidden_opcodes += 1;
        self.stats.forbidden_last = Some((admin, opcode));
        (0, SC_INVALID_OPCODE)
    }

    fn identify_page(&self, cns: u32, nsid: u32) -> Result<Vec<u8>, u16> {
        let mut page = vec![0u8; PAGE_SIZE];
        match cns & 0xFF {
            IDENTIFY_CNS_CONTROLLER => {
                page[0..2].copy_from_slice(&0x1B36u16.to_le_bytes());
                page[4..24].copy_from_slice(b"MAKEPADOS-MOCK-0001 ");
                page[24..64].copy_from_slice(b"makepad-kvm mock NVMe SSD               ");
                page[64..72].copy_from_slice(b"5DZ     ");
                page[77] = MDTS;
                page[80..84].copy_from_slice(&VS_VALUE.to_le_bytes());
                page[512] = 0x66; // submission entries of 64 bytes
                page[513] = 0x44; // completion entries of 16 bytes
                page[516..520].copy_from_slice(&1u32.to_le_bytes());
                page[525] = 1; // a volatile write cache: the driver flushes
            }
            IDENTIFY_CNS_NAMESPACE if nsid == 1 => {
                for at in [0, 8, 16] {
                    page[at..at + 8].copy_from_slice(&self.lbas.to_le_bytes());
                }
                // The current format is the last of 18: NLBAF is zero based, and FLBAS holds
                // the index in bits 3:0 and, past 16 formats, its high bits in 6:5. Every
                // other format is a 4 KiB one with 8 bytes of metadata.
                let current = LBA_FORMATS - 1;
                page[25] = current as u8;
                page[26] = (current as u8 & 0xF) | ((current as u8 >> 4) & 3) << 5;
                for format in 0..current {
                    page[128 + 4 * format..132 + 4 * format].copy_from_slice(&(12u32 << 16 | 8).to_le_bytes());
                }
                page[128 + 4 * current..132 + 4 * current].copy_from_slice(&(u32::from(self.lba_shift) << 16).to_le_bytes());
            }
            IDENTIFY_CNS_NAMESPACE => return Err(SC_INVALID_NAMESPACE),
            IDENTIFY_CNS_ACTIVE_LIST => {
                if nsid < 1 {
                    page[0..4].copy_from_slice(&1u32.to_le_bytes());
                }
            }
            _ => return Err(SC_INVALID_FIELD),
        }
        Ok(page)
    }

    fn admin(&mut self, mem: &impl GuestMem, sqe: &[u32; 16]) -> (u32, u16) {
        let opcode = sqe[0] as u8;
        let prp1 = u64::from(sqe[6]) | u64::from(sqe[7]) << 32;
        let prp2 = u64::from(sqe[8]) | u64::from(sqe[9]) << 32;
        let (qid, size) = ((sqe[10] & 0xFFFF) as usize, (sqe[10] >> 16) + 1);
        let allocated = self.allocated;
        let queue_ok = |live: bool| {
            if !(1..=allocated).contains(&qid) || live {
                Err(SC_INVALID_QUEUE_ID)
            } else if !(2..=QUEUE_ENTRIES_MAX).contains(&size) {
                Err(SC_INVALID_QUEUE_SIZE)
            } else if sqe[11] & 1 == 0 || prp1 % PAGE_SIZE as u64 != 0 {
                Err(SC_INVALID_FIELD)
            } else {
                Ok(())
            }
        };
        let done = |result: Result<(), u16>| (0, result.err().unwrap_or(0));
        match opcode {
            ADMIN_IDENTIFY => match self.identify_page(sqe[10], sqe[1]) {
                Ok(page) => {
                    let Some(spans) = self.prp_spans(mem, prp1, prp2, PAGE_SIZE) else { return (0, SC_INVALID_FIELD) };
                    let mut at = 0;
                    for (gpa, len) in spans {
                        if !self.dma_write(mem, gpa, &page[at..at + len]) {
                            return (0, SC_DATA_TRANSFER);
                        }
                        at += len;
                    }
                    (0, 0)
                }
                Err(status) => (0, status),
            },
            ADMIN_SET_FEATURES | ADMIN_GET_FEATURES if sqe[10] & 0xFF == FEATURE_QUEUE_COUNT => {
                if opcode == ADMIN_SET_FEATURES {
                    // Only before the first queue is created. As many pairs as the smaller half
                    // (submission queues low, completion queues high, zero-based) asks for.
                    if self.cqs[1..].iter().any(|cq| cq.live) {
                        return (0, SC_COMMAND_SEQUENCE);
                    }
                    self.allocated = self.grant.min((sqe[11] & 0xFFFF).min(sqe[11] >> 16) as usize + 1);
                }
                ((self.allocated as u32 - 1) * 0x1_0001, 0)
            }
            ADMIN_SET_FEATURES | ADMIN_GET_FEATURES => (0, SC_INVALID_FIELD),
            ADMIN_CREATE_CQ => done(queue_ok(self.cqs.get(qid).is_some_and(|cq| cq.live)).and_then(|()| {
                let vector = (sqe[11] >> 16) as usize;
                if vector >= MSIX_ENTRIES {
                    return Err(SC_INVALID_VECTOR);
                }
                self.cqs[qid] = Cq { base: prp1, entries: size, head: 0, tail: 0, phase: true, vector, interrupts: sqe[11] & 2 != 0, live: true };
                Ok(())
            })),
            ADMIN_CREATE_SQ => done(queue_ok(self.sqs.get(qid).is_some_and(|sq| sq.live)).and_then(|()| {
                let cq = (sqe[11] >> 16) as usize;
                if !(1..=IO_QUEUES).contains(&cq) || !self.cqs[cq].live {
                    return Err(SC_CQ_INVALID);
                }
                self.sqs[qid] = Sq { base: prp1, entries: size, head: 0, tail: 0, cq, live: true };
                Ok(())
            })),
            ADMIN_DELETE_SQ => done(if (1..=IO_QUEUES).contains(&qid) && self.sqs[qid].live {
                self.sqs[qid] = Sq::default();
                Ok(())
            } else {
                Err(SC_INVALID_QUEUE_ID)
            }),
            ADMIN_DELETE_CQ => done(if !(1..=IO_QUEUES).contains(&qid) || !self.cqs[qid].live {
                Err(SC_INVALID_QUEUE_ID)
            } else if self.sqs.iter().any(|sq| sq.live && sq.cq == qid) {
                Err(SC_INVALID_QUEUE_DELETION)
            } else {
                self.cqs[qid] = Cq::default();
                Ok(())
            }),
            _ => self.forbidden(true, opcode),
        }
    }

    fn io(&mut self, mem: &impl GuestMem, sqe: &[u32; 16]) -> (u32, u16) {
        let opcode = sqe[0] as u8;
        if ![NVM_FLUSH, NVM_WRITE, NVM_READ].contains(&opcode) {
            return self.forbidden(false, opcode);
        }
        if sqe[1] != 1 {
            return (0, SC_INVALID_NAMESPACE);
        }
        if opcode == NVM_FLUSH {
            self.stats.flushes += 1;
            return (0, if self.disk.flush() { 0 } else { SC_DATA_TRANSFER });
        }
        let prp1 = u64::from(sqe[6]) | u64::from(sqe[7]) << 32;
        let prp2 = u64::from(sqe[8]) | u64::from(sqe[9]) << 32;
        let slba = u64::from(sqe[10]) | u64::from(sqe[11]) << 32;
        let nlb = u64::from(sqe[12] & 0xFFFF) + 1;
        let Some(last) = slba.checked_add(nlb - 1).filter(|&last| last < self.lbas) else { return (0, SC_LBA_OUT_OF_RANGE) };
        let len = (nlb << self.lba_shift) as usize;
        if len > PAGE_SIZE << MDTS {
            return (0, SC_INVALID_FIELD);
        }
        if opcode == NVM_WRITE && !self.store.is_some_and(|(first_ok, last_ok)| slba >= first_ok && last <= last_ok) {
            // The strict invariant: nothing outside the MakepadOS partition is ever written.
            self.stats.writes_outside_store += 1;
            return (0, SC_WRITE_TO_READ_ONLY_RANGE);
        }
        let Some(spans) = self.prp_spans(mem, prp1, prp2, len) else { return (0, SC_INVALID_FIELD) };
        let mut data = vec![0u8; len];
        let offset = slba << self.lba_shift;
        if opcode == NVM_READ {
            self.stats.reads += 1;
            if !self.disk.read_at(offset, &mut data) {
                return (0, SC_DATA_TRANSFER);
            }
            let mut at = 0;
            for (gpa, piece) in spans {
                if !self.dma_write(mem, gpa, &data[at..at + piece]) {
                    return (0, SC_DATA_TRANSFER);
                }
                at += piece;
            }
        } else {
            let mut at = 0;
            for (gpa, piece) in spans {
                if !self.dma_read(mem, gpa, &mut data[at..at + piece]) {
                    return (0, SC_DATA_TRANSFER);
                }
                at += piece;
            }
            if !self.disk.write_at(offset, &data) {
                return (0, SC_DATA_TRANSFER);
            }
            self.stats.writes += 1;
            self.record_written(slba, last);
        }
        (0, 0)
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use host::MockSsd;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod host {
    use super::*;
    use crate::disk::DiskFile;
    use crate::mock_nv::ECAM_PHYS;
    use crate::mock_r8125::Msi;
    use crate::virtio_mmio::GuestRam;
    use makepad_os_core::pci::ecam_offset;
    use std::sync::{Mutex, MutexGuard};

    /// The mock SSD in a running machine, on an image file. Every guest access is served in
    /// its own exit, under the device's lock.
    pub struct MockSsd {
        model: Mutex<MockNvme<DiskFile>>,
        ram: GuestRam,
        irq: Msi,
    }

    impl MockSsd {
        /// The SSD's page of the ECAM window.
        pub const ECAM_PAGE: u64 = ECAM_PHYS + ecam_offset(0, DEVFN.0, DEVFN.1, DEVFN.2);

        /// Opens the image and examines its partition table as the kernel will.
        pub fn open(path: &str, ram: GuestRam, vm_fd: i32) -> Result<Self, String> {
            let mut disk = DiskFile::open(path)?;
            let lba_shift = image_lba_shift(&mut disk);
            let store = match store_window(&mut disk, lba_shift) {
                Ok((first, last)) => {
                    println!("[makepad-kvm] mock-nvme: {path}: {} B LBAs, writes allowed to LBAs {first}..={last} (the MakepadOS partition)", 1u32 << lba_shift);
                    Some((first, last))
                }
                Err(refusal) => {
                    println!("[makepad-kvm] mock-nvme: {path}: {} B LBAs, no write is allowed anywhere ({refusal:?})", 1u32 << lba_shift);
                    None
                }
            };
            Ok(Self { model: Mutex::new(MockNvme::new(disk, lba_shift, store)), ram, irq: Msi { vm_fd } })
        }

        fn model(&self) -> MutexGuard<'_, MockNvme<DiskFile>> {
            self.model.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        /// One guest access in the SSD's windows; false when `addr` is in neither.
        pub fn mmio(&self, addr: u64, is_write: bool, data: &mut [u8]) -> bool {
            let within = |base: u64, size: u64| addr.checked_sub(base).filter(|&off| off < size);
            if let Some(off) = within(BAR0_PHYS, BAR0_LEN) {
                let mut ssd = self.model();
                if is_write {
                    ssd.bar0_write(off as u32, data, &self.ram, &self.irq);
                } else {
                    ssd.bar0_read(off as u32, data, &self.irq);
                }
            } else if let Some(off) = within(Self::ECAM_PAGE, 0x1000) {
                let mut ssd = self.model();
                access_dwords(off, data, is_write, |at, value| match value {
                    None => ssd.pci.cfg_read32(at as u16),
                    Some(v) => {
                        ssd.pci.cfg_write32(at as u16, v, &self.irq);
                        0
                    }
                });
            } else {
                return false;
            }
            true
        }

        /// The device's last line, and whether every safety count is zero and BAR0 is where
        /// the monitor routes it.
        pub fn report(&self) -> (String, bool) {
            let ssd = self.model();
            let (s, (lbas, span)) = (ssd.stats, ssd.written());
            let span = span.map_or("none".to_string(), |(first, last)| format!("{first}..={last}"));
            let store = ssd.store().map_or("none".to_string(), |(first, last)| format!("{first}..={last}"));
            let forbidden = s.forbidden_last.map_or(String::new(), |(admin, opcode)| format!(" (last: {} opcode {opcode:#04x})", if admin { "admin" } else { "NVM" }));
            let line = format!(
                "commands={} reads={} writes={} flushes={} lbas_written={lbas} written_range={span} store_range={store} writes_outside_store={} forbidden_opcodes={}{forbidden} dma_writes_while_off={} enables={} shutdowns={} msi={} io_queue_commands={:?}",
                s.commands, s.reads, s.writes, s.flushes, s.writes_outside_store, s.forbidden_opcodes, s.dma_writes_while_off, s.enables, s.shutdowns, ssd.pci.msis, s.io_commands
            );
            (line, ssd.violations() == 0 && ssd.pci.bar0_in_place())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
    use makepad_os_core::gpt::{GptEntry, LbaWrite, MAKEPADOS_STORE_TYPE_GUID};
    use makepad_os_core::nvme::{build_prps, ns_geometry, shutdown_registers, Controller, NsReader};
    use makepad_os_core::pci::{describe, ConfigAccess, PciAddr, PciBar, MSIX_ENTRY_ADDR_LO, MSIX_ENTRY_DATA, MSIX_ENTRY_VECTOR_CTRL, PCI_BAR_64BIT, PCI_COMMAND};
    use std::cell::{Cell, RefCell};

    const RAM_BASE: u64 = 0x10_0000;
    const MSI_ADDR: u32 = 0xFEE0_0000;
    const MSI_DATA: u32 = 0x42;
    const ESP_TYPE_GUID: [u8; 16] = [0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B];
    /// 8 MiB of 512 B LBAs: a foreign partition at LBAs 2048..=6143, the store's behind it.
    const LBAS: u64 = 16384;
    const FOREIGN: (u64, u64) = (2048, 6143);
    const STORE: (u64, u64) = (6144, 14335);

    /// A disk in memory.
    #[derive(Clone)]
    struct MemDisk {
        bytes: Vec<u8>,
        flushes: u32,
    }

    impl SectorBackend for MemDisk {
        fn len_bytes(&self) -> u64 {
            self.bytes.len() as u64
        }
        fn read_at(&mut self, offset: u64, out: &mut [u8]) -> bool {
            self.bytes.get(offset as usize..).and_then(|b| b.get(..out.len())).map(|b| out.copy_from_slice(b)).is_some()
        }
        fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
            self.bytes.get_mut(offset as usize..).and_then(|b| b.get_mut(..data.len())).map(|b| b.copy_from_slice(data)).is_some()
        }
        fn flush(&mut self) -> bool {
            self.flushes += 1;
            true
        }
    }

    impl LbaWrite for MemDisk {
        fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), HalError> {
            self.write_at(lba * 512, buf).then_some(()).ok_or(HalError::Io)
        }
    }

    /// The test disk: a GPT, the foreign partition filled with a pattern, and with
    /// `with_store` the MakepadOS partition (empty).
    fn disk(with_store: bool) -> MemDisk {
        let mut disk = MemDisk { bytes: vec![0u8; (LBAS * 512) as usize], flushes: 0 };
        let mut entries = vec![GptEntry { type_guid: ESP_TYPE_GUID, unique_guid: [1; 16], first_lba: FOREIGN.0, last_lba: FOREIGN.1, attrs: 0 }];
        if with_store {
            entries.push(GptEntry { type_guid: MAKEPADOS_STORE_TYPE_GUID, unique_guid: [2; 16], first_lba: STORE.0, last_lba: STORE.1, attrs: 0 });
        }
        gpt::write_table(&mut disk, &NsGeometry { lba_count: LBAS, lba_shift: 9 }, *b"MOCK-NVME-DISK-0", &entries).expect("the table is written");
        for (i, byte) in disk.bytes[(FOREIGN.0 * 512) as usize..((FOREIGN.1 + 1) * 512) as usize].iter_mut().enumerate() {
            *byte = (i * 13 + i / 512) as u8;
        }
        disk
    }

    /// The machine around the model: 4 MiB of guest memory and the messages raised.
    struct Bench {
        ssd: RefCell<MockNvme<MemDisk>>,
        ram: RefCell<Vec<u8>>,
        msis: RefCell<Vec<(u64, u32)>>,
        dma_next: Cell<u64>,
        now: Cell<u64>,
    }

    impl GuestMem for Bench {
        fn read(&self, gpa: u64, dst: &mut [u8]) -> bool {
            let ram = self.ram.borrow();
            let span = gpa.checked_sub(RAM_BASE).and_then(|at| ram.get(at as usize..)?.get(..dst.len()));
            span.map(|bytes| dst.copy_from_slice(bytes)).is_some()
        }
        fn write(&self, gpa: u64, src: &[u8]) -> bool {
            let mut ram = self.ram.borrow_mut();
            let span = gpa.checked_sub(RAM_BASE).and_then(|at| ram.get_mut(at as usize..)?.get_mut(..src.len()));
            span.map(|bytes| bytes.copy_from_slice(src)).is_some()
        }
    }

    impl MsiSink for Bench {
        fn msi(&self, addr: u64, data: u32) {
            self.msis.borrow_mut().push((addr, data));
        }
    }

    impl ConfigAccess for Bench {
        fn read32(&self, offset: u16) -> u32 {
            self.ssd.borrow().pci.cfg_read32(offset)
        }
        fn write32(&self, offset: u16, value: u32) {
            self.ssd.borrow_mut().pci.cfg_write32(offset, value, self)
        }
    }

    impl Bench {
        fn new(disk: MemDisk) -> Self {
            let mut disk = disk;
            let store = store_window(&mut disk, 9).ok();
            Self { ssd: RefCell::new(MockNvme::new(disk, 9, store)), ram: RefCell::new(vec![0u8; 4 << 20]), msis: RefCell::new(Vec::new()), dma_next: Cell::new(RAM_BASE), now: Cell::new(0) }
        }

        /// What the kernel's PCI code does before a driver starts: memory decoding and bus
        /// mastering on, message 0 pointed at a vector and unmasked, MSI-X enabled.
        fn powered(disk: MemDisk) -> Self {
            let bench = Self::new(disk);
            bench.write16(PCI_COMMAND, PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER);
            (&bench).w32(MSIX_AT + MSIX_ENTRY_ADDR_LO, MSI_ADDR);
            (&bench).w32(MSIX_AT + MSIX_ENTRY_DATA, MSI_DATA);
            (&bench).w32(MSIX_AT + MSIX_ENTRY_VECTOR_CTRL, 0);
            bench.write16(CAP_MSIX as u16 + 2, MSIX_CTRL_ENABLE);
            bench
        }

        fn stats(&self) -> Stats {
            self.ssd.borrow().stats
        }

        fn disk_bytes(&self) -> Vec<u8> {
            self.ssd.borrow_mut().disk_mut().bytes.clone()
        }

        fn page(&self) -> Buf<'_> {
            Dma(self).alloc(PAGE_SIZE, false).expect("a page")
        }
    }

    impl Mmio for &Bench {
        fn r8(&self, off: u32) -> u8 {
            let mut b = [0u8; 1];
            self.ssd.borrow_mut().bar0_read(off, &mut b, *self);
            b[0]
        }
        fn r16(&self, off: u32) -> u16 {
            let mut b = [0u8; 2];
            self.ssd.borrow_mut().bar0_read(off, &mut b, *self);
            u16::from_le_bytes(b)
        }
        fn r32(&self, off: u32) -> u32 {
            let mut b = [0u8; 4];
            self.ssd.borrow_mut().bar0_read(off, &mut b, *self);
            u32::from_le_bytes(b)
        }
        fn w8(&self, off: u32, v: u8) {
            self.ssd.borrow_mut().bar0_write(off, &[v], *self, *self)
        }
        fn w16(&self, off: u32, v: u16) {
            self.ssd.borrow_mut().bar0_write(off, &v.to_le_bytes(), *self, *self)
        }
        fn w32(&self, off: u32, v: u32) {
            self.ssd.borrow_mut().bar0_write(off, &v.to_le_bytes(), *self, *self)
        }
    }

    /// A span of the bench's guest memory, as the driver's DMA buffer.
    struct Buf<'a> {
        bench: &'a Bench,
        bus: u64,
        len: usize,
    }

    impl DmaMem for Buf<'_> {
        fn bus(&self) -> u64 {
            self.bus
        }
        fn len(&self) -> usize {
            self.len
        }
        fn read(&self, off: usize, dst: &mut [u8]) {
            assert!(off + dst.len() <= self.len && GuestMem::read(self.bench, self.bus + off as u64, dst), "a DMA read outside the buffer");
        }
        fn write(&self, off: usize, src: &[u8]) {
            assert!(off + src.len() <= self.len && GuestMem::write(self.bench, self.bus + off as u64, src), "a DMA write outside the buffer");
        }
        fn r32(&self, off: usize) -> u32 {
            let mut le = [0u8; 4];
            self.read(off, &mut le);
            u32::from_le_bytes(le)
        }
        fn w32(&self, off: usize, v: u32) {
            self.write(off, &v.to_le_bytes())
        }
        fn r64(&self, off: usize) -> u64 {
            let mut le = [0u8; 8];
            self.read(off, &mut le);
            u64::from_le_bytes(le)
        }
        fn w64(&self, off: usize, v: u64) {
            self.write(off, &v.to_le_bytes())
        }
    }

    struct Dma<'a>(&'a Bench);

    impl<'a> DmaAlloc for Dma<'a> {
        type Buf = Buf<'a>;
        fn alloc(&mut self, bytes: usize, _below_4g: bool) -> Result<Buf<'a>, HalError> {
            let bus = self.0.dma_next.get();
            self.0.dma_next.set(bus + bytes.next_multiple_of(4096) as u64);
            Ok(Buf { bench: self.0, bus, len: bytes })
        }
        fn free(&mut self, _buf: Buf<'a>) {}
    }

    impl Clock for &Bench {
        fn now_ns(&self) -> u64 {
            self.now.set(self.now.get() + 1_000);
            self.now.get()
        }
        fn wait(&self, ns: u64) {
            self.now.set(self.now.get() + ns);
        }
    }

    fn pattern(len: usize, seed: u8) -> Vec<u8> {
        (0..len).map(|i| (i as u8).wrapping_mul(29).wrapping_add(seed).wrapping_add((i >> 8) as u8)).collect()
    }

    /// The device driven by hand, past the driver's own allowlist: an admin queue pair and
    /// I/O queue pair 1 of 16 entries each, and one command at a time.
    struct Raw<'a> {
        bench: &'a Bench,
        queues: [(Buf<'a>, Buf<'a>, u32); 2],
    }

    impl<'a> Raw<'a> {
        fn start(bench: &'a Bench) -> Self {
            let mut dma = Dma(bench);
            let mut pair = || (dma.alloc(PAGE_SIZE, false).expect("a queue"), dma.alloc(PAGE_SIZE, false).expect("a queue"), 0u32);
            let mut raw = Raw { bench, queues: [pair(), pair()] };
            bench.w32(reg::AQA, 15 << 16 | 15);
            bench.w64(reg::ASQ, raw.queues[0].0.bus());
            bench.w64(reg::ACQ, raw.queues[0].1.bus());
            bench.w32(reg::CC, CC_EN | 6 << 16 | 4 << 20);
            assert_eq!(bench.r32(reg::CSTS) & CSTS_RDY, CSTS_RDY, "the controller is ready");
            let (sq, cq) = (raw.queues[1].0.bus(), raw.queues[1].1.bus());
            assert_eq!(raw.command(0, ADMIN_CREATE_CQ, 0, cq, [15 << 16 | 1, 0b11, 0]), (0, 0), "the I/O completion queue");
            assert_eq!(raw.command(0, ADMIN_CREATE_SQ, 0, sq, [15 << 16 | 1, 1 << 16 | 1, 0]), (0, 0), "the I/O submission queue");
            raw
        }

        /// One command on queue `q` and its completion's `(dw0, status code)`.
        fn command(&mut self, q: usize, opcode: u8, nsid: u32, prp1: u64, cdw10: [u32; 3]) -> (u32, u16) {
            let (sq, cq, at) = &mut self.queues[q];
            let slot = (*at % 16) as usize;
            let mut sqe = [0u32; 16];
            (sqe[0], sqe[1], sqe[6], sqe[7]) = (u32::from(opcode) | (*at & 0xFFFF) << 16, nsid, prp1 as u32, (prp1 >> 32) as u32);
            sqe[10..13].copy_from_slice(&cdw10);
            for (i, word) in sqe.iter().enumerate() {
                sq.w32(slot * SQE_LEN + 4 * i, *word);
            }
            *at += 1;
            self.bench.w32(reg::DOORBELLS + 8 * q as u32, *at % 16);
            let dw3 = cq.r32(slot * CQE_LEN + 12);
            assert_eq!((dw3 & 0xFFFF, (dw3 >> 16) & 1), ((*at - 1) & 0xFFFF, ((*at - 1) / 16 + 1) % 2), "the completion of this command, in the queue's current phase");
            let dw0 = cq.r32(slot * CQE_LEN);
            self.bench.w32(reg::DOORBELLS + 8 * q as u32 + 4, *at % 16);
            (dw0, (dw3 >> 17) as u16)
        }
    }

    #[test]
    fn mock_nvme_config_space_bar64_and_msix_ok() {
        let bench = Bench::new(disk(true));
        // The kernel's own probe reads the function.
        let d = describe(&bench, PciAddr::new(0, DEVFN.0, DEVFN.1, DEVFN.2));
        assert_eq!((d.vendor_id, d.device_id, d.class, d.subclass, d.prog_if), (0x1B36, 0x0010, 0x01, 0x08, 0x02), "an NVM Express controller");
        assert_eq!(d.bars[0], PciBar { phys: BAR0_PHYS, size: BAR0_LEN, flags: PCI_BAR_64BIT, _pad: 0 }, "BAR0: 16 KiB of 64-bit memory where the firmware put it");
        assert_eq!((d.msix_cap, d.msix_table_size, d.msix_table_bir, d.msix_table_offset, d.msix_pba_bir, d.msix_pba_offset), (CAP_MSIX as u8, 8, 0, MSIX_AT, 0, MSIX_AT + MSIX_PBA_OFFSET), "MSI-X: 8 messages, table and pending bits in BAR0");
        assert_eq!(d.msi_cap, 0, "no plain MSI");
        assert!(bench.ssd.borrow().pci.bar0_in_place(), "sizing the BAR left it where it was");
        // Nothing answers before memory decoding is on.
        assert_eq!((&bench).r32(reg::VS), u32::MAX, "the registers read as all ones without memory decoding");
        bench.write16(PCI_COMMAND, PCI_CMD_MEM_SPACE);
        assert_eq!(((&bench).r64(reg::CAP), (&bench).r32(reg::VS)), (CAP_VALUE, VS_VALUE), "CAP and VS once it is on");
        // A narrow read of a wide register, and a narrow write that merges.
        assert_eq!((&bench).r8(reg::CAP + 3), 6, "the timeout byte of CAP");
        (&bench).w32(reg::AQA, 0x003F_003F);
        (&bench).w16(reg::AQA + 2, 0x000F);
        assert_eq!((&bench).r32(reg::AQA), 0x000F_003F, "a 16-bit write changed half the register");
        // A message is owed while it cannot be delivered, and sent once it can.
        bench.ssd.borrow_mut().pci.raise(0, &bench);
        assert_eq!((bench.msis.borrow().len(), (&bench).r32(MSIX_AT + MSIX_PBA_OFFSET)), (0, 1), "masked and without bus mastering: pending");
        (&bench).w32(MSIX_AT + MSIX_ENTRY_ADDR_LO, MSI_ADDR);
        (&bench).w32(MSIX_AT + MSIX_ENTRY_DATA, MSI_DATA);
        (&bench).w32(MSIX_AT + MSIX_ENTRY_VECTOR_CTRL, 0);
        bench.write16(CAP_MSIX as u16 + 2, MSIX_CTRL_ENABLE);
        assert_eq!(bench.msis.borrow().len(), 0, "without bus mastering it cannot send its message");
        bench.write16(PCI_COMMAND, PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER);
        assert_eq!((bench.msis.borrow().clone(), (&bench).r32(MSIX_AT + MSIX_PBA_OFFSET)), (vec![(u64::from(MSI_ADDR), MSI_DATA)], 0), "one message, to the entry's address with its data");
    }

    #[test]
    fn mock_nvme_driver_finds_window_writes_inside_it_and_data_survives_a_restart() {
        let bench = Bench::powered(disk(true));
        let before = bench.disk_bytes();
        let clock = &bench;
        let mut ctrl = Controller::start(&bench, &mut Dma(&bench), &clock).expect("the driver starts on the mock");
        assert_eq!((ctrl.version(), ctrl.max_transfer_bytes(), ctrl.identity().volatile_write_cache), (VS_VALUE, PAGE_SIZE << MDTS, true), "NVMe 1.4, 128 KiB a command, a volatile cache");
        let mut found = Vec::new();
        ctrl.namespaces(&clock, |nsid, ns| found.push((nsid, ns))).expect("the namespaces are listed");
        assert_eq!(found.len(), 1, "one namespace");
        let (nsid, ns) = &found[0];
        assert_eq!((*nsid, ns.nsze, ns.lba_shift, ns.metadata_bytes, ns.protection), (1, LBAS, 9, 0, 0), "namespace 1 in LBA format 17 of 18: 512 B, no metadata");
        let geometry = ns_geometry(ns).expect("a geometry the driver takes");
        let bounce = bench.page();
        let mut scratch = vec![0u8; 1024];
        let w = gpt::examine_namespace(&mut NsReader { ctrl: &mut ctrl, clock: &clock, nsid: 1, lba_shift: 9, bounce: &bounce }, 1, &geometry, &mut scratch).expect("the kernel's examination grants a window");
        assert_eq!((w.first_lba(), w.last_lba()), STORE, "the window is the MakepadOS partition");
        assert_eq!(bench.ssd.borrow().store(), Some(STORE), "and the device allows writes to exactly that range");
        assert_eq!(bench.stats().writes, 0, "examining the disk wrote nothing");

        // Three pages from mid-page (PRP1 with an offset and a list), then a flush.
        let mut dma = Dma(&bench);
        let data = dma.alloc(3 * PAGE_SIZE, false).expect("data pages");
        let back = dma.alloc(3 * PAGE_SIZE, false).expect("read-back pages");
        let len = 2 * PAGE_SIZE + 512;
        let sent = pattern(len, 0x5A);
        data.write(0xE00, &sent);
        let pages = |buf: &Buf| [buf.bus(), buf.bus() + PAGE_SIZE as u64, buf.bus() + 2 * PAGE_SIZE as u64];
        let slba = w.lba_of_block(3);
        let (prp1, prp2) = build_prps(&pages(&data), 0xE00, ctrl.prp_list()).expect("PRPs for three pages");
        ctrl.write(&clock, &w, slba, (len >> 9) as u32, prp1, prp2).expect("a write inside the window");
        ctrl.flush(&clock, &w).expect("a flush");
        let (prp1, prp2) = build_prps(&pages(&back), 0x200, ctrl.prp_list()).expect("PRPs for the read");
        ctrl.read(&clock, 1, slba, (len >> 9) as u32, prp1, prp2).expect("the read back");
        let mut got = vec![0u8; len];
        back.read(0x200, &mut got);
        assert!(got == sent, "what was written is read back through another PRP layout");
        assert!(!bench.msis.borrow().is_empty(), "completions raise the interrupt");

        // The machine is handed on (a kexec): a clean shutdown, then a new driver instance.
        shutdown_registers(&&bench, &clock);
        assert_eq!(((&bench).r32(reg::CC) & CC_EN, (&bench).r32(reg::CSTS) & CSTS_RDY, bench.stats().shutdowns), (0, 0, 1), "shut down cleanly and disabled");
        let after_stop = (bench.ram.borrow().clone(), bench.stats().dma_writes);
        (&bench).w32(reg::DOORBELLS, 1);
        (&bench).w32(reg::DOORBELLS + 8, 1);
        assert!(*bench.ram.borrow() == after_stop.0 && bench.stats().dma_writes == after_stop.1, "a disabled controller writes nothing into memory, whatever doorbell is written");
        let mut ctrl = Controller::start(&bench, &mut Dma(&bench), &clock).expect("the next kernel's driver starts");
        ctrl.read(&clock, 1, slba, (len >> 9) as u32, prp1, prp2).expect("the read after the restart");
        let mut got = vec![0u8; len];
        back.read(0x200, &mut got);
        assert!(got == sent, "the data is still on the disk");

        // What the device recorded, and what the disk shows.
        let now = bench.disk_bytes();
        let at = (slba * 512) as usize;
        assert!(now[..at] == before[..at] && now[at + len..] == before[at + len..], "no byte outside the written LBAs changed: the table and the foreign partition are intact");
        let (lbas, span) = bench.ssd.borrow().written();
        assert_eq!((lbas, span), ((len >> 9) as u64, Some((slba, slba + (len >> 9) as u64 - 1))), "every LBA written is on record, all inside the store partition");
        let stats = bench.stats();
        assert_eq!((stats.writes, stats.flushes, stats.enables), (1, 1, 2), "one write, one flush, two kernels");
        assert_eq!((stats.forbidden_opcodes, stats.writes_outside_store, stats.dma_writes_while_off, bench.ssd.borrow().violations()), (0, 0, 0, 0), "no safety count moved");
        assert!(bench.ssd.borrow_mut().disk_mut().flushes >= 2, "the flush and the shutdown reached the disk");
    }

    #[test]
    fn mock_nvme_forbidden_opcodes_and_writes_outside_the_store_are_refused_and_counted() {
        let bench = Bench::powered(disk(true));
        let before = bench.disk_bytes();
        let mut raw = Raw::start(&bench);
        let page = bench.page();
        page.write(0, &pattern(PAGE_SIZE, 0x33));

        // Admin: Format NVM, Sanitize, firmware and namespace management, security.
        for (n, opcode) in [0x80u8, 0x84, 0x10, 0x11, 0x0D, 0x15, 0x81].into_iter().enumerate() {
            assert_eq!(raw.command(0, opcode, 1, page.bus(), [0, 0, 0]), (0, SC_INVALID_OPCODE), "admin opcode {opcode:#04x} is refused");
            assert_eq!((bench.stats().forbidden_opcodes, bench.stats().forbidden_last), (n as u64 + 1, Some((true, opcode))), "and counted");
        }
        // NVM: Write Uncorrectable, Compare, Write Zeroes, Dataset Management, Verify, Copy.
        for (n, opcode) in [0x04u8, 0x05, 0x08, 0x09, 0x0C, 0x19].into_iter().enumerate() {
            assert_eq!(raw.command(1, opcode, 1, page.bus(), [STORE.0 as u32, 0, 7]), (0, SC_INVALID_OPCODE), "NVM opcode {opcode:#04x} is refused, also inside the store partition");
            assert_eq!((bench.stats().forbidden_opcodes, bench.stats().forbidden_last), (n as u64 + 8, Some((false, opcode))), "and counted");
        }
        assert!(bench.disk_bytes() == before, "none of them changed a byte of the disk");

        // Writes outside the MakepadOS partition: the table, the foreign partition, the LBA
        // before the partition and the one after it, and a range that leaves it.
        for (n, (slba, nlb)) in [(0u64, 1u32), (1, 1), (FOREIGN.0, 8), (STORE.0 - 1, 1), (STORE.0 - 1, 2), (STORE.1, 2), (STORE.1 + 1, 1), (LBAS - 1, 1)].into_iter().enumerate() {
            assert_eq!(raw.command(1, NVM_WRITE, 1, page.bus(), [slba as u32, 0, nlb - 1]), (0, SC_WRITE_TO_READ_ONLY_RANGE), "a write of {nlb} LBAs at {slba} is refused");
            assert_eq!(bench.stats().writes_outside_store, n as u64 + 1, "and counted");
        }
        assert!(bench.disk_bytes() == before && bench.stats().writes == 0, "not one of them reached the disk");
        assert_eq!(bench.ssd.borrow().written(), (0, None), "no LBA is on record as written");
        assert_eq!(bench.ssd.borrow().violations(), 13 + 8, "every violation is in the count that fails a run");

        // The edges of the partition itself are fine, and reads are fine anywhere.
        assert_eq!(raw.command(1, NVM_WRITE, 1, page.bus(), [STORE.0 as u32, 0, 7]), (0, 0), "the first 4 KiB of the partition");
        assert_eq!(raw.command(1, NVM_WRITE, 1, page.bus(), [(STORE.1 - 7) as u32, 0, 7]), (0, 0), "the last 4 KiB of the partition");
        assert_eq!(raw.command(1, NVM_READ, 1, page.bus(), [FOREIGN.0 as u32, 0, 7]), (0, 0), "a read of the foreign partition");
        let mut got = vec![0u8; PAGE_SIZE];
        page.read(0, &mut got);
        assert!(got[..] == before[(FOREIGN.0 * 512) as usize..][..PAGE_SIZE], "which reads what is there");
        assert_eq!(raw.command(1, NVM_READ, 1, page.bus(), [LBAS as u32, 0, 0]), (0, SC_LBA_OUT_OF_RANGE), "a read past the namespace");
        assert_eq!(raw.command(1, NVM_READ, 2, page.bus(), [0, 0, 0]), (0, SC_INVALID_NAMESPACE), "a read of a namespace that is not there");
        assert_eq!(bench.ssd.borrow().written(), (16, Some((STORE.0, STORE.1))), "16 LBAs on record: the partition's first and last 8");

        // Queue handling the driver relies on.
        assert_eq!(raw.command(0, ADMIN_GET_FEATURES, 0, 0, [FEATURE_QUEUE_COUNT, 0, 0]), (3 << 16 | 3, 0), "four queue pairs are there");
        assert_eq!(raw.command(0, ADMIN_SET_FEATURES, 0, 0, [FEATURE_QUEUE_COUNT, 0, 0]), (0, SC_COMMAND_SEQUENCE), "their number is fixed once a queue exists");
        assert_eq!(raw.command(0, ADMIN_CREATE_CQ, 0, page.bus(), [15 << 16 | 1, 0b11, 0]), (0, SC_INVALID_QUEUE_ID), "queue 1 exists already");
        assert_eq!(raw.command(0, ADMIN_CREATE_SQ, 0, page.bus(), [15 << 16 | 2, 2 << 16 | 1, 0]), (0, SC_CQ_INVALID), "a submission queue needs its completion queue first");
        assert_eq!(raw.command(0, ADMIN_DELETE_CQ, 0, 0, [1, 0, 0]), (0, SC_INVALID_QUEUE_DELETION), "a completion queue in use is not deleted");
        assert_eq!((raw.command(0, ADMIN_DELETE_SQ, 0, 0, [1, 0, 0]), raw.command(0, ADMIN_DELETE_CQ, 0, 0, [1, 0, 0])), ((0, 0), (0, 0)), "submission queue first, then its completion queue");
        assert_eq!(bench.stats().dma_writes_while_off, 0, "and through all of it nothing was written into memory while the device was off");
    }

    /// The driver on several queues: each has its own message, and a grant of one is enough.
    #[test]
    fn mock_nvme_driver_runs_on_the_queues_it_is_granted() {
        for (grant, wanted, queues) in [(IO_QUEUES, 8, 4), (IO_QUEUES, 3, 3), (2, 4, 2), (1, 4, 1), (IO_QUEUES, 1, 1)] {
            let bench = Bench::powered(disk(true));
            bench.ssd.borrow_mut().grant = grant;
            for n in 0..IO_QUEUES as u32 {
                let entry = MSIX_AT + n * MSIX_ENTRY_LEN;
                (&bench).w32(entry + MSIX_ENTRY_ADDR_LO, MSI_ADDR);
                (&bench).w32(entry + MSIX_ENTRY_DATA, MSI_DATA + n);
                (&bench).w32(entry + MSIX_ENTRY_VECTOR_CTRL, 0);
            }
            let clock = &bench;
            let mut ctrl = Controller::start_queues(&bench, &mut Dma(&bench), &clock, wanted).expect("the driver starts on the mock");
            assert_eq!(ctrl.io_queues(), queues, "{wanted} asked, {grant} granted");
            let page = bench.page();
            for round in 1..=2 {
                let mut taken: Vec<_> = (0..queues).map(|n| ctrl.take_queue(n).expect("a queue")).collect();
                for (n, queue) in taken.iter_mut().enumerate() {
                    bench.msis.borrow_mut().clear();
                    queue.submit_read(&clock, 0, 1, FOREIGN.0, 8, page.bus(), 0).expect("a read");
                    assert_eq!(*bench.msis.borrow(), [(u64::from(MSI_ADDR), MSI_DATA + n as u32)], "queue {n} raises its own message");
                    queue.reap(&clock, |slot, answer| assert_eq!((slot, answer), (0, Ok(())))).expect("its completion");
                    assert_eq!((queue.in_flight(), bench.stats().io_commands[n]), (0, round), "queue {n} carried its command");
                }
                taken.into_iter().for_each(|queue| ctrl.put_queue(queue));
                ctrl.restart(&clock).expect("the controller restarts");
                assert_eq!(ctrl.io_queues(), queues, "with the same queues");
            }
            assert_eq!(bench.ssd.borrow().violations(), 0, "no safety count moved");
        }
    }

    #[test]
    fn mock_nvme_disk_without_store_partition_takes_no_write() {
        let bench = Bench::powered(disk(false));
        let before = bench.disk_bytes();
        assert_eq!(bench.ssd.borrow().store(), None, "the monitor's examination grants nothing");
        let clock = &bench;
        let mut ctrl = Controller::start(&bench, &mut Dma(&bench), &clock).expect("the driver starts on the mock");
        let mut found = Vec::new();
        ctrl.namespaces(&clock, |nsid, ns| found.push((nsid, ns))).expect("the namespaces are listed");
        let geometry = ns_geometry(&found[0].1).expect("a geometry the driver takes");
        let bounce = bench.page();
        let mut scratch = vec![0u8; 1024];
        let refusal = gpt::examine_namespace(&mut NsReader { ctrl: &mut ctrl, clock: &clock, nsid: 1, lba_shift: 9, bounce: &bounce }, 1, &geometry, &mut scratch).expect_err("a disk of foreign partitions only");
        assert_eq!(refusal, GptRefusal::NoStorePartition, "the kernel's examination grants nothing either: read-only");
        ctrl.read(&clock, 1, FOREIGN.0, 8, bounce.bus(), 0).expect("reads work");
        shutdown_registers(&&bench, &clock);
        // Even by hand, no LBA of this disk can be written.
        let mut raw = Raw::start(&bench);
        for slba in [0, FOREIGN.0, STORE.0, LBAS - 8] {
            assert_eq!(raw.command(1, NVM_WRITE, 1, bounce.bus(), [slba as u32, 0, 7]), (0, SC_WRITE_TO_READ_ONLY_RANGE), "a write at LBA {slba} is refused");
        }
        assert!(bench.disk_bytes() == before, "the disk is byte for byte what it was");
        assert_eq!((bench.stats().writes, bench.ssd.borrow().written(), bench.stats().writes_outside_store), (0, (0, None), 4), "0 writes, and the four attempts are counted");
    }
}
