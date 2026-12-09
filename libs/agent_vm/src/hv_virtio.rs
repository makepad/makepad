//! The device model the MakepadOS Type-1 micro-hypervisor gives its Linux
//! guest: VirtIO over MMIO (version 2, split virtqueues) with a vsock, a
//! console, a block device and a file-system stub, and the dispatch from a
//! vCPU exit to those devices.
//!
//! It is the same contract Apple's Virtualization.framework fulfils on
//! macOS: the guest init finds a virtio-vsock stream to the host and speaks
//! `agent_vm_proto` over it. The hypervisor's architecture code (VT-x on
//! x86_64, EL2 on arm64) implements [`Vcpu`] and [`GuestMem`]; everything
//! here is shared.
//!
//! This module uses `core` and `alloc` only, takes no locks and does no I/O
//! of its own, so the kernel can build it as it is.
//!
//! The guest is untrusted: every address, length and index it puts in a
//! queue is checked, chains are bounded by the queue size, and a queue the
//! guest broke marks the device `NEEDS_RESET` instead of being followed.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;

// ---- guest memory ----

/// An access outside the guest's RAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemFault {
    pub gpa: u64,
    pub len: usize,
}

/// The guest's physical memory, as the device model reads and writes it.
pub trait GuestMem {
    fn read(&self, gpa: u64, buf: &mut [u8]) -> Result<(), MemFault>;
    fn write(&mut self, gpa: u64, data: &[u8]) -> Result<(), MemFault>;
}

/// One flat block of RAM at a base address.
pub struct VecGuestMem {
    base: u64,
    bytes: Vec<u8>,
}

impl VecGuestMem {
    pub fn new(base: u64, len: usize) -> Self {
        Self { base, bytes: vec![0; len] }
    }

    fn range(&self, gpa: u64, len: usize) -> Result<core::ops::Range<usize>, MemFault> {
        let fault = MemFault { gpa, len };
        let start = usize::try_from(gpa.checked_sub(self.base).ok_or(fault)?).map_err(|_| fault)?;
        let end = start.checked_add(len).ok_or(fault)?;
        if end > self.bytes.len() {
            return Err(fault);
        }
        Ok(start..end)
    }
}

impl GuestMem for VecGuestMem {
    fn read(&self, gpa: u64, buf: &mut [u8]) -> Result<(), MemFault> {
        let range = self.range(gpa, buf.len())?;
        buf.copy_from_slice(&self.bytes[range]);
        Ok(())
    }

    fn write(&mut self, gpa: u64, data: &[u8]) -> Result<(), MemFault> {
        let range = self.range(gpa, data.len())?;
        self.bytes[range].copy_from_slice(data);
        Ok(())
    }
}

fn read_u16(mem: &dyn GuestMem, gpa: u64) -> Result<u16, MemFault> {
    let mut buf = [0u8; 2];
    mem.read(gpa, &mut buf)?;
    Ok(u16::from_le_bytes(buf))
}

fn read_u32(mem: &dyn GuestMem, gpa: u64) -> Result<u32, MemFault> {
    let mut buf = [0u8; 4];
    mem.read(gpa, &mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

fn read_u64(mem: &dyn GuestMem, gpa: u64) -> Result<u64, MemFault> {
    let mut buf = [0u8; 8];
    mem.read(gpa, &mut buf)?;
    Ok(u64::from_le_bytes(buf))
}

// ---- split virtqueues ----

/// Why a queue could not be served. The device then needs a reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueError {
    /// A ring or a buffer lies outside guest RAM.
    Mem(MemFault),
    /// A descriptor index beyond the queue, or a chain longer than it.
    BadChain,
    /// An indirect descriptor: a feature this device never offered.
    Indirect,
}

impl From<MemFault> for QueueError {
    fn from(fault: MemFault) -> Self {
        QueueError::Mem(fault)
    }
}

const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;
const DESC_F_INDIRECT: u16 = 4;

/// One buffer of a descriptor chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub gpa: u64,
    pub len: u32,
}

/// A request the driver made available: the buffers the device reads, then
/// the buffers it writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DescChain {
    pub head: u16,
    pub readable: Vec<Segment>,
    pub writable: Vec<Segment>,
}

/// One split virtqueue as the driver configured it.
#[derive(Clone, Debug, Default)]
pub struct Virtqueue {
    pub size: u16,
    pub ready: bool,
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
    next_avail: u16,
    next_used: u16,
}

impl Virtqueue {
    /// Whether the driver has made a chain available that was not taken yet.
    pub fn has_available(&self, mem: &dyn GuestMem) -> Result<bool, QueueError> {
        if !self.ready || self.size == 0 {
            return Ok(false);
        }
        Ok(read_u16(mem, self.avail.wrapping_add(2))? != self.next_avail)
    }

    /// Takes the next available chain.
    pub fn pop(&mut self, mem: &dyn GuestMem) -> Result<Option<DescChain>, QueueError> {
        if !self.has_available(mem)? {
            return Ok(None);
        }
        let slot = u64::from(self.next_avail % self.size);
        let head = read_u16(mem, self.avail.wrapping_add(4 + 2 * slot))?;
        let mut chain = DescChain { head, readable: Vec::new(), writable: Vec::new() };
        let mut index = head;
        // A chain has at most `size` descriptors: more means a loop.
        for _ in 0..self.size {
            if index >= self.size {
                return Err(QueueError::BadChain);
            }
            let entry = self.desc.wrapping_add(16 * u64::from(index));
            let segment = Segment { gpa: read_u64(mem, entry)?, len: read_u32(mem, entry.wrapping_add(8))? };
            let flags = read_u16(mem, entry.wrapping_add(12))?;
            if flags & DESC_F_INDIRECT != 0 {
                return Err(QueueError::Indirect);
            }
            if flags & DESC_F_WRITE != 0 {
                chain.writable.push(segment);
            } else if chain.writable.is_empty() {
                chain.readable.push(segment);
            } else {
                // The driver's buffers come before the device's.
                return Err(QueueError::BadChain);
            }
            if flags & DESC_F_NEXT == 0 {
                self.next_avail = self.next_avail.wrapping_add(1);
                return Ok(Some(chain));
            }
            index = read_u16(mem, entry.wrapping_add(14))?;
        }
        Err(QueueError::BadChain)
    }

    /// Returns a chain to the driver, with the bytes written into it.
    pub fn push_used(&mut self, mem: &mut dyn GuestMem, head: u16, written: u32) -> Result<(), QueueError> {
        let slot = u64::from(self.next_used % self.size.max(1));
        let entry = self.used.wrapping_add(4 + 8 * slot);
        mem.write(entry, &u32::from(head).to_le_bytes())?;
        mem.write(entry.wrapping_add(4), &written.to_le_bytes())?;
        self.next_used = self.next_used.wrapping_add(1);
        mem.write(self.used.wrapping_add(2), &self.next_used.to_le_bytes())?;
        Ok(())
    }
}

/// Bytes left in a list of segments.
fn segments_len(segments: &[Segment]) -> u64 {
    segments.iter().map(|s| u64::from(s.len)).sum()
}

/// Reads through a chain's readable buffers as one byte stream.
pub struct ChainReader<'a> {
    segments: &'a [Segment],
    offset: u32,
}

impl<'a> ChainReader<'a> {
    pub fn new(segments: &'a [Segment]) -> Self {
        Self { segments, offset: 0 }
    }

    pub fn remaining(&self) -> u64 {
        segments_len(self.segments) - u64::from(self.offset)
    }

    /// Fills `buf` from the chain; the bytes read (less than `buf.len()`
    /// only at the chain's end).
    pub fn read(&mut self, mem: &dyn GuestMem, buf: &mut [u8]) -> Result<usize, QueueError> {
        let mut done = 0;
        while done < buf.len() {
            let Some(segment) = self.segments.first() else { break };
            let left = (segment.len - self.offset) as usize;
            if left == 0 {
                self.segments = &self.segments[1..];
                self.offset = 0;
                continue;
            }
            let take = left.min(buf.len() - done);
            mem.read(segment.gpa.wrapping_add(u64::from(self.offset)), &mut buf[done..done + take])?;
            self.offset += take as u32;
            done += take;
        }
        Ok(done)
    }
}

/// Writes through a chain's writable buffers as one byte stream.
pub struct ChainWriter<'a> {
    segments: &'a [Segment],
    offset: u32,
    written: u32,
}

impl<'a> ChainWriter<'a> {
    pub fn new(segments: &'a [Segment]) -> Self {
        Self { segments, offset: 0, written: 0 }
    }

    pub fn remaining(&self) -> u64 {
        segments_len(self.segments) - u64::from(self.offset)
    }

    /// Bytes written so far: what `push_used` reports.
    pub fn written(&self) -> u32 {
        self.written
    }

    /// Writes `data` into the chain; the bytes written (less than
    /// `data.len()` only when the chain is full).
    pub fn write(&mut self, mem: &mut dyn GuestMem, data: &[u8]) -> Result<usize, QueueError> {
        let mut done = 0;
        while done < data.len() {
            let Some(segment) = self.segments.first() else { break };
            let left = (segment.len - self.offset) as usize;
            if left == 0 {
                self.segments = &self.segments[1..];
                self.offset = 0;
                continue;
            }
            let take = left.min(data.len() - done);
            mem.write(segment.gpa.wrapping_add(u64::from(self.offset)), &data[done..done + take])?;
            self.offset += take as u32;
            self.written = self.written.saturating_add(take as u32);
            done += take;
        }
        Ok(done)
    }
}

// ---- the MMIO transport ----

/// Register offsets of a VirtIO-MMIO device (VirtIO 1.2, section 4.2.2).
pub mod reg {
    pub const MAGIC: u64 = 0x000;
    pub const VERSION: u64 = 0x004;
    pub const DEVICE_ID: u64 = 0x008;
    pub const VENDOR_ID: u64 = 0x00c;
    pub const DEVICE_FEATURES: u64 = 0x010;
    pub const DEVICE_FEATURES_SEL: u64 = 0x014;
    pub const DRIVER_FEATURES: u64 = 0x020;
    pub const DRIVER_FEATURES_SEL: u64 = 0x024;
    pub const QUEUE_SEL: u64 = 0x030;
    pub const QUEUE_NUM_MAX: u64 = 0x034;
    pub const QUEUE_NUM: u64 = 0x038;
    pub const QUEUE_READY: u64 = 0x044;
    pub const QUEUE_NOTIFY: u64 = 0x050;
    pub const INTERRUPT_STATUS: u64 = 0x060;
    pub const INTERRUPT_ACK: u64 = 0x064;
    pub const STATUS: u64 = 0x070;
    pub const QUEUE_DESC_LOW: u64 = 0x080;
    pub const QUEUE_DESC_HIGH: u64 = 0x084;
    pub const QUEUE_DRIVER_LOW: u64 = 0x090;
    pub const QUEUE_DRIVER_HIGH: u64 = 0x094;
    pub const QUEUE_DEVICE_LOW: u64 = 0x0a0;
    pub const QUEUE_DEVICE_HIGH: u64 = 0x0a4;
    pub const CONFIG_GENERATION: u64 = 0x0fc;
    pub const CONFIG: u64 = 0x100;
}

/// `"virt"`, little-endian.
pub const MMIO_MAGIC: u32 = 0x7472_6976;
pub const MMIO_VERSION: u32 = 2;
/// `"MPAD"`.
pub const MMIO_VENDOR: u32 = 0x4441_504d;
/// Bytes of address space one device takes.
pub const MMIO_SIZE: u64 = 0x200;

/// Bits of the device status register.
pub mod status {
    pub const ACKNOWLEDGE: u32 = 1;
    pub const DRIVER: u32 = 2;
    pub const DRIVER_OK: u32 = 4;
    pub const FEATURES_OK: u32 = 8;
    pub const NEEDS_RESET: u32 = 64;
    pub const FAILED: u32 = 128;
}

/// The device follows VirtIO 1.0 or later; every device here requires it.
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
/// Interrupt status: a used buffer.
pub const INT_USED: u32 = 1;
/// Interrupt status: a configuration change (also raised with NEEDS_RESET).
pub const INT_CONFIG: u32 = 2;

/// A device behind the MMIO transport.
pub trait VirtioDevice {
    fn device_id(&self) -> u32;
    /// The device's own feature bits; the transport adds `VERSION_1`.
    fn features(&self) -> u64;
    fn queue_count(&self) -> usize;
    fn queue_max_size(&self) -> u16 {
        256
    }
    /// Reads the device configuration space at `offset`.
    fn read_config(&self, offset: u64, data: &mut [u8]);
    /// Serves every queue: takes what the driver made available and places
    /// what the device has for it. `true` when a buffer was returned to the
    /// driver (the transport then raises the interrupt).
    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut dyn GuestMem) -> Result<bool, QueueError>;
    /// Forgets everything the driver set up.
    fn reset(&mut self);
}

/// Copies `data[offset..]` into `out`, zero beyond the end: how a device
/// answers a configuration read of any width.
fn config_bytes(data: &[u8], offset: u64, out: &mut [u8]) {
    for (i, byte) in out.iter_mut().enumerate() {
        let index = usize::try_from(offset).ok().and_then(|o| o.checked_add(i));
        *byte = index.and_then(|index| data.get(index)).copied().unwrap_or(0);
    }
}

/// A [`VirtioDevice`] with its MMIO registers.
pub struct VirtioMmio<D: VirtioDevice> {
    device: D,
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    queues: Vec<Virtqueue>,
    interrupt_status: u32,
}

impl<D: VirtioDevice> VirtioMmio<D> {
    pub fn new(device: D) -> Self {
        let queues = vec![Virtqueue::default(); device.queue_count()];
        Self {
            device,
            status: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            queues,
            interrupt_status: 0,
        }
    }

    pub fn device(&self) -> &D {
        &self.device
    }

    pub fn device_mut(&mut self) -> &mut D {
        &mut self.device
    }

    pub fn status(&self) -> u32 {
        self.status
    }

    fn offered_features(&self) -> u64 {
        self.device.features() | VIRTIO_F_VERSION_1
    }

    fn selected_queue(&mut self) -> Option<&mut Virtqueue> {
        self.queues.get_mut(self.queue_sel as usize)
    }

    fn reset(&mut self) {
        self.status = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        self.interrupt_status = 0;
        for queue in &mut self.queues {
            *queue = Virtqueue::default();
        }
        self.device.reset();
    }

    /// Serves the queues if the driver is up. `true` when the interrupt line
    /// went up.
    fn service(&mut self, mem: &mut dyn GuestMem) -> bool {
        if self.status & status::DRIVER_OK == 0 || self.status & status::NEEDS_RESET != 0 {
            return false;
        }
        match self.device.process(&mut self.queues, mem) {
            Ok(false) => false,
            Ok(true) => {
                self.interrupt_status |= INT_USED;
                true
            }
            Err(_) => {
                // The driver gave a queue that cannot be followed: stop
                // touching guest memory and ask for a reset.
                self.status |= status::NEEDS_RESET;
                self.interrupt_status |= INT_CONFIG;
                true
            }
        }
    }
}

/// What the VMM needs of a device at an MMIO address.
pub trait MmioDevice {
    /// A guest read of `size` bytes at `offset` into the device.
    fn mmio_read(&mut self, offset: u64, size: u8) -> u64;
    /// A guest write. `true` when the interrupt line went up.
    fn mmio_write(&mut self, offset: u64, size: u8, value: u64, mem: &mut dyn GuestMem) -> bool;
    /// Lets the device place data that arrived from the host side. `true`
    /// when the interrupt line went up.
    fn poll(&mut self, mem: &mut dyn GuestMem) -> bool;
    /// The level of the device's interrupt line.
    fn irq_pending(&self) -> bool;
}

impl<D: VirtioDevice> MmioDevice for VirtioMmio<D> {
    fn mmio_read(&mut self, offset: u64, size: u8) -> u64 {
        if offset >= reg::CONFIG {
            let mut buf = [0u8; 8];
            let size = (size as usize).min(8);
            self.device.read_config(offset - reg::CONFIG, &mut buf[..size]);
            return u64::from_le_bytes(buf);
        }
        if size != 4 {
            return 0;
        }
        let value = match offset {
            reg::MAGIC => MMIO_MAGIC,
            reg::VERSION => MMIO_VERSION,
            reg::DEVICE_ID => self.device.device_id(),
            reg::VENDOR_ID => MMIO_VENDOR,
            reg::DEVICE_FEATURES => match self.device_features_sel {
                0 => self.offered_features() as u32,
                1 => (self.offered_features() >> 32) as u32,
                _ => 0,
            },
            reg::QUEUE_NUM_MAX => match self.queues.get(self.queue_sel as usize) {
                Some(_) => u32::from(self.device.queue_max_size()),
                None => 0,
            },
            reg::QUEUE_READY => self.queues.get(self.queue_sel as usize).map_or(0, |q| u32::from(q.ready)),
            reg::INTERRUPT_STATUS => self.interrupt_status,
            reg::STATUS => self.status,
            reg::CONFIG_GENERATION => 0,
            _ => 0,
        };
        u64::from(value)
    }

    fn mmio_write(&mut self, offset: u64, size: u8, value: u64, mem: &mut dyn GuestMem) -> bool {
        // Registers are 32 bits wide; the configuration space of these
        // devices is read-only.
        if offset >= reg::CONFIG || size != 4 {
            return false;
        }
        let value = value as u32;
        let max = self.device.queue_max_size();
        let set_low = |addr: &mut u64| *addr = (*addr & !0xffff_ffff) | u64::from(value);
        let set_high = |addr: &mut u64| *addr = (*addr & 0xffff_ffff) | (u64::from(value) << 32);
        match offset {
            reg::DEVICE_FEATURES_SEL => self.device_features_sel = value,
            reg::DRIVER_FEATURES_SEL => self.driver_features_sel = value,
            reg::DRIVER_FEATURES => match self.driver_features_sel {
                0 => self.driver_features = (self.driver_features & !0xffff_ffff) | u64::from(value),
                1 => self.driver_features = (self.driver_features & 0xffff_ffff) | (u64::from(value) << 32),
                _ => {}
            },
            reg::QUEUE_SEL => self.queue_sel = value,
            reg::QUEUE_NUM => {
                if let Some(queue) = self.selected_queue().filter(|q| !q.ready) {
                    let valid = value != 0 && value.is_power_of_two() && value <= u32::from(max);
                    queue.size = if valid { value as u16 } else { 0 };
                }
            }
            reg::QUEUE_READY => {
                if let Some(queue) = self.selected_queue() {
                    queue.ready = value & 1 != 0 && queue.size != 0;
                }
            }
            reg::QUEUE_DESC_LOW => {
                if let Some(queue) = self.selected_queue().filter(|q| !q.ready) {
                    set_low(&mut queue.desc);
                }
            }
            reg::QUEUE_DESC_HIGH => {
                if let Some(queue) = self.selected_queue().filter(|q| !q.ready) {
                    set_high(&mut queue.desc);
                }
            }
            reg::QUEUE_DRIVER_LOW => {
                if let Some(queue) = self.selected_queue().filter(|q| !q.ready) {
                    set_low(&mut queue.avail);
                }
            }
            reg::QUEUE_DRIVER_HIGH => {
                if let Some(queue) = self.selected_queue().filter(|q| !q.ready) {
                    set_high(&mut queue.avail);
                }
            }
            reg::QUEUE_DEVICE_LOW => {
                if let Some(queue) = self.selected_queue().filter(|q| !q.ready) {
                    set_low(&mut queue.used);
                }
            }
            reg::QUEUE_DEVICE_HIGH => {
                if let Some(queue) = self.selected_queue().filter(|q| !q.ready) {
                    set_high(&mut queue.used);
                }
            }
            reg::QUEUE_NOTIFY => return self.service(mem),
            reg::INTERRUPT_ACK => self.interrupt_status &= !value,
            reg::STATUS => {
                if value == 0 {
                    self.reset();
                } else {
                    let mut next = value;
                    // The driver may only accept what was offered, and must
                    // accept VERSION_1: these are not legacy devices.
                    let acceptable = self.driver_features & !self.offered_features() == 0
                        && self.driver_features & VIRTIO_F_VERSION_1 != 0;
                    if next & status::FEATURES_OK != 0 && !acceptable {
                        next &= !status::FEATURES_OK;
                    }
                    // Only a reset clears NEEDS_RESET.
                    self.status = next | (self.status & status::NEEDS_RESET);
                }
            }
            _ => {}
        }
        false
    }

    fn poll(&mut self, mem: &mut dyn GuestMem) -> bool {
        self.service(mem)
    }

    fn irq_pending(&self) -> bool {
        self.interrupt_status != 0
    }
}

include!("hv_virtio_devices.rs");

// ---- vCPU exits and the VMM ----

/// Why a vCPU left the guest, in the terms VT-x and EL2 share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HypervisorExit {
    /// The guest read `size` bytes at an address with no RAM behind it (an
    /// EPT violation or a stage-2 data abort, decoded).
    MmioRead { gpa: u64, size: u8 },
    MmioWrite { gpa: u64, size: u8, value: u64 },
    /// The guest idles until its next interrupt (HLT, WFI).
    Halt,
    /// The guest asked to power off or reset.
    Shutdown,
    /// Anything the device model has no answer for.
    Unhandled { reason: u64 },
}

/// What the vCPU does after an exit was handled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitAction {
    /// Re-enter the guest past the instruction that exited.
    Resume,
    /// Complete the guest's read with this value, then re-enter.
    ResumeWithValue(u64),
    /// Leave the vCPU idle until an interrupt line goes up.
    WaitForInterrupt,
    Stop(StopReason),
}

/// Why the guest does not run any more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    GuestShutdown,
    /// An access to an address that is neither RAM nor a device.
    BadAccess { gpa: u64 },
    Unhandled { reason: u64 },
}

/// The architecture's vCPU: VMX on x86_64, EL2 on arm64.
pub trait Vcpu {
    /// Runs the guest until it exits.
    fn run(&mut self) -> HypervisorExit;
    /// Sets the level of a guest interrupt line (vIOAPIC pin, vGIC SPI).
    fn set_irq(&mut self, irq: u32, level: bool);
}

struct Slot {
    base: u64,
    irq: u32,
    level: bool,
    device: Box<dyn MmioDevice>,
}

/// The micro-VM's device side: MMIO devices by address, each with an
/// interrupt line.
#[derive(Default)]
pub struct MicroVmVmm {
    slots: Vec<Slot>,
}

impl MicroVmVmm {
    pub fn new() -> Self {
        Self::default()
    }

    /// Places a device at `base` (it takes [`MMIO_SIZE`] bytes) on interrupt
    /// line `irq`. `None` when the range overlaps another device.
    pub fn add_device(&mut self, base: u64, irq: u32, device: Box<dyn MmioDevice>) -> Option<usize> {
        let end = base.checked_add(MMIO_SIZE)?;
        if self.slots.iter().any(|slot| base < slot.base + MMIO_SIZE && slot.base < end) {
            return None;
        }
        self.slots.push(Slot { base, irq, level: false, device });
        Some(self.slots.len() - 1)
    }

    /// The `(base, irq)` of every device, for the guest's device tree or
    /// `virtio_mmio.device=` kernel parameters.
    pub fn layout(&self) -> Vec<(u64, u32)> {
        self.slots.iter().map(|slot| (slot.base, slot.irq)).collect()
    }

    fn slot_at(&mut self, gpa: u64) -> Option<&mut Slot> {
        self.slots.iter_mut().find(|slot| (slot.base..slot.base + MMIO_SIZE).contains(&gpa))
    }

    /// Handles one exit against the devices.
    pub fn handle_exit(&mut self, exit: HypervisorExit, mem: &mut dyn GuestMem) -> ExitAction {
        match exit {
            HypervisorExit::MmioRead { gpa, size } => match self.slot_at(gpa) {
                Some(slot) => ExitAction::ResumeWithValue(slot.device.mmio_read(gpa - slot.base, size)),
                None => ExitAction::Stop(StopReason::BadAccess { gpa }),
            },
            HypervisorExit::MmioWrite { gpa, size, value } => match self.slot_at(gpa) {
                Some(slot) => {
                    slot.device.mmio_write(gpa - slot.base, size, value, mem);
                    ExitAction::Resume
                }
                None => ExitAction::Stop(StopReason::BadAccess { gpa }),
            },
            HypervisorExit::Halt => ExitAction::WaitForInterrupt,
            HypervisorExit::Shutdown => ExitAction::Stop(StopReason::GuestShutdown),
            HypervisorExit::Unhandled { reason } => ExitAction::Stop(StopReason::Unhandled { reason }),
        }
    }

    /// Lets every device place what arrived from the host side.
    pub fn poll_devices(&mut self, mem: &mut dyn GuestMem) {
        for slot in &mut self.slots {
            slot.device.poll(mem);
        }
    }

    /// Brings the vCPU's interrupt lines in step with the devices; `true`
    /// when a line is up.
    pub fn sync_irqs(&mut self, vcpu: &mut dyn Vcpu) -> bool {
        let mut any = false;
        for slot in &mut self.slots {
            let level = slot.device.irq_pending();
            if level != slot.level {
                slot.level = level;
                vcpu.set_irq(slot.irq, level);
            }
            any |= level;
        }
        any
    }

    /// One turn of the run loop: enter the guest, handle its exit, update
    /// the interrupt lines. The caller loops, waits on `WaitForInterrupt`
    /// (polling the devices when host data arrives) and ends on `Stop`.
    pub fn run_once(&mut self, vcpu: &mut dyn Vcpu, mem: &mut dyn GuestMem) -> ExitAction {
        let exit = vcpu.run();
        let action = self.handle_exit(exit, mem);
        self.sync_irqs(vcpu);
        action
    }
}

#[cfg(test)]
#[path = "hv_virtio_tests.rs"]
mod tests;
