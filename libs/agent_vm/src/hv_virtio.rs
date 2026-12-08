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

// ---- console ----

pub const VIRTIO_ID_BLOCK: u32 = 2;
pub const VIRTIO_ID_CONSOLE: u32 = 3;
pub const VIRTIO_ID_VSOCK: u32 = 19;
pub const VIRTIO_ID_FS: u32 = 26;

/// Guest output a console or a vsock connection holds for the host before
/// the device stops taking more from the guest (the guest's writes then
/// wait; nothing is dropped).
const HOST_BUFFER: usize = 256 * 1024;

/// A virtio console: the guest's `hvc0`, for boot logs and an emergency
/// shell. Queue 0 carries host-to-guest bytes, queue 1 guest-to-host.
#[derive(Default)]
pub struct VirtioConsoleDevice {
    input: VecDeque<u8>,
    output: Vec<u8>,
}

impl VirtioConsoleDevice {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes for the guest to read. The VMM polls the device afterwards.
    pub fn push_input(&mut self, data: &[u8]) {
        self.input.extend(data);
    }

    /// What the guest wrote since the last call.
    pub fn take_output(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.output)
    }
}

impl VirtioDevice for VirtioConsoleDevice {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_CONSOLE
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_count(&self) -> usize {
        2
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // cols, rows (u16 each), max_nr_ports, emerg_wr (u32 each).
        let mut config = [0u8; 12];
        config[0..2].copy_from_slice(&80u16.to_le_bytes());
        config[2..4].copy_from_slice(&24u16.to_le_bytes());
        config[4..8].copy_from_slice(&1u32.to_le_bytes());
        config_bytes(&config, offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut dyn GuestMem) -> Result<bool, QueueError> {
        let mut used = false;
        let (rx, tx) = queues.split_at_mut(1);
        let (rx, tx) = (&mut rx[0], &mut tx[0]);
        while self.output.len() < HOST_BUFFER {
            let Some(chain) = tx.pop(mem)? else { break };
            let mut reader = ChainReader::new(&chain.readable);
            let mut buf = [0u8; 1024];
            loop {
                let n = reader.read(mem, &mut buf)?;
                if n == 0 {
                    break;
                }
                self.output.extend_from_slice(&buf[..n]);
            }
            tx.push_used(mem, chain.head, 0)?;
            used = true;
        }
        while !self.input.is_empty() {
            let Some(chain) = rx.pop(mem)? else { break };
            let mut writer = ChainWriter::new(&chain.writable);
            while writer.remaining() > 0 && !self.input.is_empty() {
                let (front, _) = self.input.as_slices();
                let n = writer.write(mem, front)?;
                self.input.drain(..n);
            }
            rx.push_used(mem, chain.head, writer.written())?;
            used = true;
        }
        Ok(used)
    }

    fn reset(&mut self) {
        self.input.clear();
    }
}

// ---- block ----

/// What a block device stores its sectors in.
pub trait BlockBackend {
    /// The size in bytes.
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Fills `buf` from `offset`; `false` on an I/O error.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool;
    /// Stores `data` at `offset`; `false` on an I/O error.
    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool;
    fn flush(&mut self) -> bool {
        true
    }
}

/// A block device held in memory (an image loaded whole).
pub struct MemBlock(pub Vec<u8>);

impl BlockBackend for MemBlock {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        let range = usize::try_from(offset).ok().and_then(|start| Some(start..start.checked_add(buf.len())?));
        match range.and_then(|range| self.0.get(range)) {
            Some(bytes) => {
                buf.copy_from_slice(bytes);
                true
            }
            None => false,
        }
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
        let range = usize::try_from(offset).ok().and_then(|start| Some(start..start.checked_add(data.len())?));
        match range.and_then(|range| self.0.get_mut(range)) {
            Some(bytes) => {
                bytes.copy_from_slice(data);
                true
            }
            None => false,
        }
    }
}

const BLK_T_IN: u32 = 0;
const BLK_T_OUT: u32 = 1;
const BLK_T_FLUSH: u32 = 4;
const BLK_T_GET_ID: u32 = 8;
const BLK_S_OK: u8 = 0;
const BLK_S_IOERR: u8 = 1;
const BLK_S_UNSUPP: u8 = 2;
const BLK_F_RO: u64 = 1 << 5;
const BLK_F_FLUSH: u64 = 1 << 9;
const SECTOR: u64 = 512;

/// A virtio block device: the guest's root file system image, read-only by
/// default.
pub struct VirtioBlkDevice {
    backend: Box<dyn BlockBackend>,
    read_only: bool,
}

impl VirtioBlkDevice {
    pub fn new(backend: Box<dyn BlockBackend>, read_only: bool) -> Self {
        Self { backend, read_only }
    }

    /// Serves one request; the bytes written into the chain.
    fn request(&mut self, chain: &DescChain, mem: &mut dyn GuestMem) -> Result<u32, QueueError> {
        let mut reader = ChainReader::new(&chain.readable);
        let mut writer = ChainWriter::new(&chain.writable);
        let Some(data_room) = writer.remaining().checked_sub(1) else {
            // No room for the status byte: nothing can be answered.
            return Ok(0);
        };
        let mut header = [0u8; 16];
        let header_ok = reader.read(mem, &mut header)? == header.len();
        let kind = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let sector = u64::from_le_bytes([
            header[8], header[9], header[10], header[11], header[12], header[13], header[14], header[15],
        ]);
        let mut buf = vec![0u8; 64 * 1024];
        // Whether `len` bytes from `sector` lie inside the device.
        let in_range = |backend: &dyn BlockBackend, len: u64| {
            len % SECTOR == 0
                && sector.checked_mul(SECTOR).and_then(|start| start.checked_add(len)).is_some_and(|end| end <= backend.len())
        };
        let status = if !header_ok {
            BLK_S_IOERR
        } else {
            match kind {
                BLK_T_IN if in_range(self.backend.as_ref(), data_room) => {
                    let mut offset = sector * SECTOR;
                    let mut left = data_room;
                    let mut ok = true;
                    while left > 0 && ok {
                        let n = left.min(buf.len() as u64) as usize;
                        ok = self.backend.read_at(offset, &mut buf[..n]);
                        if ok {
                            writer.write(mem, &buf[..n])?;
                            offset += n as u64;
                            left -= n as u64;
                        }
                    }
                    if ok { BLK_S_OK } else { BLK_S_IOERR }
                }
                BLK_T_OUT if !self.read_only && in_range(self.backend.as_ref(), reader.remaining()) => {
                    let mut offset = sector * SECTOR;
                    let mut ok = true;
                    loop {
                        let n = reader.read(mem, &mut buf)?;
                        if n == 0 || !ok {
                            break;
                        }
                        ok = self.backend.write_at(offset, &buf[..n]);
                        offset += n as u64;
                    }
                    if ok { BLK_S_OK } else { BLK_S_IOERR }
                }
                BLK_T_IN | BLK_T_OUT => BLK_S_IOERR,
                BLK_T_FLUSH => {
                    if self.backend.flush() { BLK_S_OK } else { BLK_S_IOERR }
                }
                BLK_T_GET_ID => {
                    let mut id = [0u8; 20];
                    let name = b"makepad-agent-vm";
                    id[..name.len()].copy_from_slice(name);
                    writer.write(mem, &id[..(data_room.min(20)) as usize])?;
                    BLK_S_OK
                }
                _ => BLK_S_UNSUPP,
            }
        };
        // The status byte is the last byte of the chain's writable part.
        let skip = writer.remaining() - 1;
        let zeros = [0u8; 512];
        let mut left = skip;
        while left > 0 {
            let n = left.min(zeros.len() as u64) as usize;
            writer.write(mem, &zeros[..n])?;
            left -= n as u64;
        }
        writer.write(mem, &[status])?;
        Ok(writer.written())
    }
}

impl VirtioDevice for VirtioBlkDevice {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_BLOCK
    }

    fn features(&self) -> u64 {
        BLK_F_FLUSH | if self.read_only { BLK_F_RO } else { 0 }
    }

    fn queue_count(&self) -> usize {
        1
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // The capacity in 512-byte sectors.
        config_bytes(&(self.backend.len() / SECTOR).to_le_bytes(), offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut dyn GuestMem) -> Result<bool, QueueError> {
        let mut used = false;
        while let Some(chain) = queues[0].pop(mem)? {
            let written = self.request(&chain, mem)?;
            queues[0].push_used(mem, chain.head, written)?;
            used = true;
        }
        Ok(used)
    }

    fn reset(&mut self) {}
}

// ---- vsock ----

/// The context id of the host, on every vsock.
pub const VSOCK_CID_HOST: u64 = 2;
const VSOCK_HEADER: usize = 44;
const VSOCK_TYPE_STREAM: u16 = 1;
const VSOCK_OP_REQUEST: u16 = 1;
const VSOCK_OP_RESPONSE: u16 = 2;
const VSOCK_OP_RST: u16 = 3;
const VSOCK_OP_SHUTDOWN: u16 = 4;
const VSOCK_OP_RW: u16 = 5;
const VSOCK_OP_CREDIT_UPDATE: u16 = 6;
const VSOCK_OP_CREDIT_REQUEST: u16 = 7;
/// The largest payload of one packet in either direction.
const VSOCK_MAX_PAYLOAD: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct VsockHeader {
    src_cid: u64,
    dst_cid: u64,
    src_port: u32,
    dst_port: u32,
    len: u32,
    kind: u16,
    op: u16,
    flags: u32,
    buf_alloc: u32,
    fwd_cnt: u32,
}

impl VsockHeader {
    fn decode(b: &[u8; VSOCK_HEADER]) -> Self {
        let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let u64_at = |i: usize| u64::from(u32_at(i)) | (u64::from(u32_at(i + 4)) << 32);
        Self {
            src_cid: u64_at(0),
            dst_cid: u64_at(8),
            src_port: u32_at(16),
            dst_port: u32_at(20),
            len: u32_at(24),
            kind: u16::from_le_bytes([b[28], b[29]]),
            op: u16::from_le_bytes([b[30], b[31]]),
            flags: u32_at(32),
            buf_alloc: u32_at(36),
            fwd_cnt: u32_at(40),
        }
    }

    fn encode(&self) -> [u8; VSOCK_HEADER] {
        let mut b = [0u8; VSOCK_HEADER];
        b[0..8].copy_from_slice(&self.src_cid.to_le_bytes());
        b[8..16].copy_from_slice(&self.dst_cid.to_le_bytes());
        b[16..20].copy_from_slice(&self.src_port.to_le_bytes());
        b[20..24].copy_from_slice(&self.dst_port.to_le_bytes());
        b[24..28].copy_from_slice(&self.len.to_le_bytes());
        b[28..30].copy_from_slice(&self.kind.to_le_bytes());
        b[30..32].copy_from_slice(&self.op.to_le_bytes());
        b[32..36].copy_from_slice(&self.flags.to_le_bytes());
        b[36..40].copy_from_slice(&self.buf_alloc.to_le_bytes());
        b[40..44].copy_from_slice(&self.fwd_cnt.to_le_bytes());
        b
    }
}

/// A stream the guest opened to a host port.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VsockConnId {
    pub guest_port: u32,
    pub host_port: u32,
}

struct VsockConn {
    id: VsockConnId,
    /// Guest-to-host bytes the host has not read yet.
    inbound: VecDeque<u8>,
    /// Host-to-guest bytes not yet placed in the guest's buffers.
    outbound: VecDeque<u8>,
    /// Bytes the host has read from `inbound`, ever (what the guest's credit
    /// is counted against).
    fwd_cnt: u32,
    /// Bytes sent to the guest, ever.
    tx_cnt: u32,
    peer_buf_alloc: u32,
    peer_fwd_cnt: u32,
    /// The guest shut the stream down; the host may still read what is left.
    peer_closed: bool,
    /// The host read since the guest last heard its credit.
    credit_stale: bool,
}

impl VsockConn {
    /// Bytes the guest still has room for.
    fn peer_credit(&self) -> u32 {
        self.peer_buf_alloc.saturating_sub(self.tx_cnt.wrapping_sub(self.peer_fwd_cnt))
    }
}

/// A virtio socket device: the one channel between the guest init and the
/// host supervisor. The guest connects to a port the host listens on; the
/// host then reads and writes the stream with [`recv`](Self::recv) and
/// [`send`](Self::send) and feeds the bytes to the protocol's frame decoder.
///
/// Queue 0 carries host-to-guest packets, queue 1 guest-to-host, queue 2
/// (events) is unused.
pub struct VirtioVsockDevice {
    guest_cid: u64,
    listening: Vec<u32>,
    conns: Vec<VsockConn>,
    accepted: VecDeque<VsockConnId>,
    /// Replies that carry no data (RESPONSE, RST, CREDIT_UPDATE).
    replies: VecDeque<VsockHeader>,
}

impl VirtioVsockDevice {
    /// A device for the guest with context id `guest_cid` (3 or above).
    pub fn new(guest_cid: u64) -> Self {
        Self { guest_cid, listening: Vec::new(), conns: Vec::new(), accepted: VecDeque::new(), replies: VecDeque::new() }
    }

    /// Lets the guest connect to `port` on the host.
    pub fn listen(&mut self, port: u32) {
        if !self.listening.contains(&port) {
            self.listening.push(port);
        }
    }

    /// The next stream the guest opened.
    pub fn accept(&mut self) -> Option<VsockConnId> {
        self.accepted.pop_front()
    }

    fn conn_mut(&mut self, id: VsockConnId) -> Option<&mut VsockConn> {
        self.conns.iter_mut().find(|conn| conn.id == id)
    }

    /// Whether the stream is open, or closed by the guest with bytes still
    /// to read.
    pub fn is_open(&self, id: VsockConnId) -> bool {
        self.conns.iter().any(|conn| conn.id == id && (!conn.peer_closed || !conn.inbound.is_empty()))
    }

    /// Takes up to `max` bytes the guest sent on `id`.
    pub fn recv(&mut self, id: VsockConnId, max: usize) -> Vec<u8> {
        let Some(conn) = self.conn_mut(id) else {
            return Vec::new();
        };
        let take = max.min(conn.inbound.len());
        let data: Vec<u8> = conn.inbound.drain(..take).collect();
        conn.fwd_cnt = conn.fwd_cnt.wrapping_add(take as u32);
        conn.credit_stale |= take > 0;
        data
    }

    /// Queues bytes for the guest on `id`. They leave as the guest's credit
    /// and buffers allow; the VMM polls the device afterwards.
    pub fn send(&mut self, id: VsockConnId, data: &[u8]) -> bool {
        match self.conn_mut(id).filter(|conn| !conn.peer_closed) {
            Some(conn) => {
                conn.outbound.extend(data);
                true
            }
            None => false,
        }
    }

    /// Host-to-guest bytes still waiting on `id`.
    pub fn pending_out(&self, id: VsockConnId) -> usize {
        self.conns.iter().find(|conn| conn.id == id).map_or(0, |conn| conn.outbound.len())
    }

    /// Closes the stream from the host side.
    pub fn close(&mut self, id: VsockConnId) {
        if let Some(index) = self.conns.iter().position(|conn| conn.id == id) {
            let conn = self.conns.remove(index);
            self.replies.push_back(self.reply(&conn.id, VSOCK_OP_RST, conn.fwd_cnt));
        }
    }

    fn reply(&self, id: &VsockConnId, op: u16, fwd_cnt: u32) -> VsockHeader {
        VsockHeader {
            src_cid: VSOCK_CID_HOST,
            dst_cid: self.guest_cid,
            src_port: id.host_port,
            dst_port: id.guest_port,
            len: 0,
            kind: VSOCK_TYPE_STREAM,
            op,
            flags: 0,
            buf_alloc: HOST_BUFFER as u32,
            fwd_cnt,
        }
    }

    /// One packet from the guest.
    fn guest_packet(&mut self, header: VsockHeader, payload: &[u8]) {
        if header.src_cid != self.guest_cid || header.dst_cid != VSOCK_CID_HOST {
            return;
        }
        let id = VsockConnId { guest_port: header.src_port, host_port: header.dst_port };
        if header.kind != VSOCK_TYPE_STREAM {
            self.replies.push_back(self.reply(&id, VSOCK_OP_RST, 0));
            return;
        }
        let known = self.conns.iter().position(|conn| conn.id == id);
        if let Some(index) = known {
            let conn = &mut self.conns[index];
            conn.peer_buf_alloc = header.buf_alloc;
            conn.peer_fwd_cnt = header.fwd_cnt;
        }
        match (header.op, known) {
            (VSOCK_OP_REQUEST, None) if self.listening.contains(&id.host_port) => {
                self.conns.push(VsockConn {
                    id,
                    inbound: VecDeque::new(),
                    outbound: VecDeque::new(),
                    fwd_cnt: 0,
                    tx_cnt: 0,
                    peer_buf_alloc: header.buf_alloc,
                    peer_fwd_cnt: header.fwd_cnt,
                    peer_closed: false,
                    credit_stale: false,
                });
                self.accepted.push_back(id);
                self.replies.push_back(self.reply(&id, VSOCK_OP_RESPONSE, 0));
            }
            (VSOCK_OP_RW, Some(index)) => {
                let conn = &mut self.conns[index];
                // The guest was told how much room there is; sending past it
                // breaks the stream rather than growing the buffer.
                if conn.peer_closed || conn.inbound.len() + payload.len() > HOST_BUFFER {
                    let conn = self.conns.remove(index);
                    self.replies.push_back(self.reply(&id, VSOCK_OP_RST, conn.fwd_cnt));
                } else {
                    conn.inbound.extend(payload);
                }
            }
            (VSOCK_OP_SHUTDOWN, Some(index)) => {
                let conn = &mut self.conns[index];
                conn.peer_closed = true;
                conn.outbound.clear();
                let fwd_cnt = conn.fwd_cnt;
                self.replies.push_back(self.reply(&id, VSOCK_OP_RST, fwd_cnt));
            }
            (VSOCK_OP_RST, Some(index)) => {
                self.conns[index].peer_closed = true;
                self.conns[index].outbound.clear();
            }
            (VSOCK_OP_CREDIT_REQUEST, Some(index)) => self.conns[index].credit_stale = true,
            (VSOCK_OP_CREDIT_UPDATE, Some(_)) | (VSOCK_OP_RST, None) => {}
            // Anything else has no stream to belong to.
            _ => self.replies.push_back(self.reply(&id, VSOCK_OP_RST, 0)),
        }
    }

    /// The next packet for the guest that fits `room` bytes of payload.
    fn next_for_guest(&mut self, room: usize) -> Option<(VsockHeader, Vec<u8>)> {
        if let Some(header) = self.replies.pop_front() {
            return Some((header, Vec::new()));
        }
        // Streams the guest closed and the host has emptied are forgotten.
        self.conns.retain(|conn| !conn.peer_closed || !conn.inbound.is_empty());
        if let Some(index) = self.conns.iter().position(|conn| conn.credit_stale) {
            self.conns[index].credit_stale = false;
            let (id, fwd_cnt) = (self.conns[index].id, self.conns[index].fwd_cnt);
            return Some((self.reply(&id, VSOCK_OP_CREDIT_UPDATE, fwd_cnt), Vec::new()));
        }
        let index = self.conns.iter().position(|conn| !conn.outbound.is_empty() && conn.peer_credit() > 0)?;
        let take = room.min(VSOCK_MAX_PAYLOAD).min(self.conns[index].peer_credit() as usize).min(self.conns[index].outbound.len());
        if take == 0 {
            return None;
        }
        let conn = &mut self.conns[index];
        let payload: Vec<u8> = conn.outbound.drain(..take).collect();
        conn.tx_cnt = conn.tx_cnt.wrapping_add(take as u32);
        let (id, fwd_cnt) = (conn.id, conn.fwd_cnt);
        let mut header = self.reply(&id, VSOCK_OP_RW, fwd_cnt);
        header.len = take as u32;
        Some((header, payload))
    }

    fn has_for_guest(&self) -> bool {
        !self.replies.is_empty()
            || self.conns.iter().any(|conn| conn.credit_stale || (!conn.outbound.is_empty() && conn.peer_credit() > 0))
    }
}

impl VirtioDevice for VirtioVsockDevice {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_VSOCK
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_count(&self) -> usize {
        3
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        config_bytes(&self.guest_cid.to_le_bytes(), offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut dyn GuestMem) -> Result<bool, QueueError> {
        let mut used = false;
        // Guest to host.
        while let Some(chain) = queues[1].pop(mem)? {
            let mut reader = ChainReader::new(&chain.readable);
            let mut raw = [0u8; VSOCK_HEADER];
            if reader.read(mem, &mut raw)? == VSOCK_HEADER {
                let header = VsockHeader::decode(&raw);
                // A packet that claims more than it carries, or more than a
                // packet may, is dropped whole.
                let len = header.len as usize;
                if len <= VSOCK_MAX_PAYLOAD && len as u64 <= reader.remaining() {
                    let mut payload = vec![0u8; len];
                    reader.read(mem, &mut payload)?;
                    self.guest_packet(header, &payload);
                }
            }
            queues[1].push_used(mem, chain.head, 0)?;
            used = true;
        }
        // Host to guest: a buffer is taken only when there is a packet.
        while self.has_for_guest() {
            let Some(chain) = queues[0].pop(mem)? else { break };
            let mut writer = ChainWriter::new(&chain.writable);
            let room = (writer.remaining() as usize).saturating_sub(VSOCK_HEADER);
            if writer.remaining() >= VSOCK_HEADER as u64 {
                if let Some((header, payload)) = self.next_for_guest(room) {
                    writer.write(mem, &header.encode())?;
                    writer.write(mem, &payload)?;
                }
            }
            queues[0].push_used(mem, chain.head, writer.written())?;
            used = true;
        }
        Ok(used)
    }

    fn reset(&mut self) {
        self.conns.clear();
        self.accepted.clear();
        self.replies.clear();
    }
}

// ---- file system stub ----

const FUSE_IN_HEADER: usize = 40;
const ENOSYS: i32 = 38;

/// The place of the virtio-fs device, without a file system behind it yet.
///
/// The guest finds a device with the workspace tag, so its mount is a clean
/// "not implemented" instead of a hang: every FUSE request is answered with
/// `ENOSYS`. Serving the scoped workspace through it is the hypervisor
/// lane's work; on macOS the framework's own virtio-fs does it.
pub struct VirtioFsStub {
    tag: [u8; 36],
    /// Requests answered so far.
    pub refused: u64,
}

impl VirtioFsStub {
    /// A stub with mount tag `tag` (cut at 36 bytes).
    pub fn new(tag: &str) -> Self {
        let mut bytes = [0u8; 36];
        let len = tag.len().min(36);
        bytes[..len].copy_from_slice(&tag.as_bytes()[..len]);
        Self { tag: bytes, refused: 0 }
    }
}

impl VirtioDevice for VirtioFsStub {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_FS
    }

    fn features(&self) -> u64 {
        0
    }

    /// The high-priority queue and one request queue.
    fn queue_count(&self) -> usize {
        2
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // The tag, then the number of request queues.
        let mut config = [0u8; 40];
        config[..36].copy_from_slice(&self.tag);
        config[36..40].copy_from_slice(&1u32.to_le_bytes());
        config_bytes(&config, offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut dyn GuestMem) -> Result<bool, QueueError> {
        let mut used = false;
        for queue in queues.iter_mut() {
            while let Some(chain) = queue.pop(mem)? {
                let mut request = [0u8; FUSE_IN_HEADER];
                let complete = ChainReader::new(&chain.readable).read(mem, &mut request)? == FUSE_IN_HEADER;
                let mut writer = ChainWriter::new(&chain.writable);
                // fuse_out_header: len, error, unique. Requests without a
                // reply buffer (FORGET) get none.
                if complete && writer.remaining() >= 16 {
                    let mut reply = [0u8; 16];
                    reply[0..4].copy_from_slice(&16u32.to_le_bytes());
                    reply[4..8].copy_from_slice(&(-ENOSYS).to_le_bytes());
                    reply[8..16].copy_from_slice(&request[8..16]);
                    writer.write(mem, &reply)?;
                }
                queue.push_used(mem, chain.head, writer.written())?;
                self.refused += 1;
                used = true;
            }
        }
        Ok(used)
    }

    fn reset(&mut self) {}
}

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
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use makepad_agent_vm_proto::{encode_frame, FrameDecoder, Message, STREAM_CONTROL, STREAM_PTY, VSOCK_PORT};

    const RAM_BASE: u64 = 0x8000_0000;
    const RAM_SIZE: usize = 1 << 20;
    const QUEUE_SIZE: u16 = 8;

    /// The guest's virtio driver, reduced to what a test needs: it sets a
    /// device up through its registers and exchanges chains with it.
    struct Driver {
        mem: VecGuestMem,
        next_buffer: u64,
        avail_idx: BTreeMap<u32, u16>,
        used_seen: BTreeMap<u32, u16>,
        next_desc: BTreeMap<u32, u16>,
        /// The writable buffers of each chain, by queue and head.
        buffers: BTreeMap<(u32, u16), Vec<Segment>>,
    }

    impl Driver {
        fn new() -> Self {
            Self {
                mem: VecGuestMem::new(RAM_BASE, RAM_SIZE),
                next_buffer: RAM_BASE + 0x40000,
                avail_idx: BTreeMap::new(),
                used_seen: BTreeMap::new(),
                next_desc: BTreeMap::new(),
                buffers: BTreeMap::new(),
            }
        }

        fn queue_base(queue: u32) -> u64 {
            RAM_BASE + 0x1000 + u64::from(queue) * 0x3000
        }

        /// The status handshake and every queue, as a Linux guest does it.
        fn init(&mut self, dev: &mut dyn MmioDevice, queues: u32) {
            assert_eq!(dev.mmio_read(reg::MAGIC, 4), u64::from(MMIO_MAGIC));
            assert_eq!(dev.mmio_read(reg::VERSION, 4), 2);
            dev.mmio_write(reg::STATUS, 4, 0, &mut self.mem);
            dev.mmio_write(reg::STATUS, 4, u64::from(status::ACKNOWLEDGE | status::DRIVER), &mut self.mem);
            dev.mmio_write(reg::DEVICE_FEATURES_SEL, 4, 1, &mut self.mem);
            let high = dev.mmio_read(reg::DEVICE_FEATURES, 4);
            assert_eq!(high & 1, 1, "VERSION_1 is offered");
            dev.mmio_write(reg::DEVICE_FEATURES_SEL, 4, 0, &mut self.mem);
            let low = dev.mmio_read(reg::DEVICE_FEATURES, 4);
            dev.mmio_write(reg::DRIVER_FEATURES_SEL, 4, 0, &mut self.mem);
            dev.mmio_write(reg::DRIVER_FEATURES, 4, low, &mut self.mem);
            dev.mmio_write(reg::DRIVER_FEATURES_SEL, 4, 1, &mut self.mem);
            dev.mmio_write(reg::DRIVER_FEATURES, 4, 1, &mut self.mem);
            let st = status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK;
            dev.mmio_write(reg::STATUS, 4, u64::from(st), &mut self.mem);
            assert_eq!(dev.mmio_read(reg::STATUS, 4), u64::from(st), "features accepted");
            for queue in 0..queues {
                let base = Self::queue_base(queue);
                dev.mmio_write(reg::QUEUE_SEL, 4, u64::from(queue), &mut self.mem);
                assert!(dev.mmio_read(reg::QUEUE_NUM_MAX, 4) >= u64::from(QUEUE_SIZE));
                dev.mmio_write(reg::QUEUE_NUM, 4, u64::from(QUEUE_SIZE), &mut self.mem);
                for (low, high, addr) in [
                    (reg::QUEUE_DESC_LOW, reg::QUEUE_DESC_HIGH, base),
                    (reg::QUEUE_DRIVER_LOW, reg::QUEUE_DRIVER_HIGH, base + 0x1000),
                    (reg::QUEUE_DEVICE_LOW, reg::QUEUE_DEVICE_HIGH, base + 0x2000),
                ] {
                    dev.mmio_write(low, 4, addr & 0xffff_ffff, &mut self.mem);
                    dev.mmio_write(high, 4, addr >> 32, &mut self.mem);
                }
                dev.mmio_write(reg::QUEUE_READY, 4, 1, &mut self.mem);
                assert_eq!(dev.mmio_read(reg::QUEUE_READY, 4), 1);
            }
            dev.mmio_write(reg::STATUS, 4, u64::from(st | status::DRIVER_OK), &mut self.mem);
        }

        fn alloc(&mut self, len: u32) -> u64 {
            let gpa = self.next_buffer;
            self.next_buffer += u64::from(len.max(1)).next_multiple_of(16);
            gpa
        }

        /// Makes a chain available: `readable` holds the driver's data,
        /// `writable` the sizes of the buffers the device may fill.
        fn offer(&mut self, queue: u32, readable: &[&[u8]], writable: &[u32]) -> u16 {
            let base = Self::queue_base(queue);
            let mut segments = Vec::new();
            for data in readable {
                let gpa = self.alloc(data.len() as u32);
                self.mem.write(gpa, data).unwrap();
                segments.push((Segment { gpa, len: data.len() as u32 }, false));
            }
            let mut out = Vec::new();
            for len in writable {
                let segment = Segment { gpa: self.alloc(*len), len: *len };
                out.push(segment);
                segments.push((segment, true));
            }
            let first = *self.next_desc.entry(queue).or_default();
            for (i, (segment, write)) in segments.iter().enumerate() {
                let index = (first + i as u16) % QUEUE_SIZE;
                let last = i + 1 == segments.len();
                let flags = if *write { DESC_F_WRITE } else { 0 } | if last { 0 } else { DESC_F_NEXT };
                let entry = base + 16 * u64::from(index);
                self.mem.write(entry, &segment.gpa.to_le_bytes()).unwrap();
                self.mem.write(entry + 8, &segment.len.to_le_bytes()).unwrap();
                self.mem.write(entry + 12, &flags.to_le_bytes()).unwrap();
                self.mem.write(entry + 14, &((index + 1) % QUEUE_SIZE).to_le_bytes()).unwrap();
            }
            self.next_desc.insert(queue, (first + segments.len() as u16) % QUEUE_SIZE);
            let idx = self.avail_idx.entry(queue).or_default();
            self.mem.write(base + 0x1000 + 4 + 2 * u64::from(*idx % QUEUE_SIZE), &first.to_le_bytes()).unwrap();
            *idx = idx.wrapping_add(1);
            let idx = *idx;
            self.mem.write(base + 0x1000 + 2, &idx.to_le_bytes()).unwrap();
            self.buffers.insert((queue, first), out);
            first
        }

        fn notify(&mut self, dev: &mut dyn MmioDevice, queue: u32) -> bool {
            dev.mmio_write(reg::QUEUE_NOTIFY, 4, u64::from(queue), &mut self.mem)
        }

        /// The next chain the device returned: its head and what the device
        /// wrote into it.
        fn used(&mut self, queue: u32) -> Option<(u16, Vec<u8>)> {
            let base = Self::queue_base(queue) + 0x2000;
            let seen = self.used_seen.entry(queue).or_default();
            if read_u16(&self.mem, base + 2).unwrap() == *seen {
                return None;
            }
            let entry = base + 4 + 8 * u64::from(*seen % QUEUE_SIZE);
            *seen = seen.wrapping_add(1);
            let head = read_u32(&self.mem, entry).unwrap() as u16;
            let mut left = read_u32(&self.mem, entry + 4).unwrap() as usize;
            let mut data = Vec::new();
            for segment in self.buffers.remove(&(queue, head)).unwrap_or_default() {
                let take = left.min(segment.len as usize);
                let mut buf = vec![0u8; take];
                self.mem.read(segment.gpa, &mut buf).unwrap();
                data.extend(buf);
                left -= take;
            }
            Some((head, data))
        }
    }

    #[test]
    fn mmio_registers_identify_and_negotiate() {
        let mut dev = VirtioMmio::new(VirtioConsoleDevice::new());
        let mut mem = VecGuestMem::new(RAM_BASE, 4096);
        assert_eq!(dev.mmio_read(reg::MAGIC, 4), 0x7472_6976);
        assert_eq!(dev.mmio_read(reg::VERSION, 4), 2);
        assert_eq!(dev.mmio_read(reg::DEVICE_ID, 4), u64::from(VIRTIO_ID_CONSOLE));
        assert_eq!(dev.mmio_read(reg::VENDOR_ID, 4), u64::from(MMIO_VENDOR));
        assert_eq!(dev.mmio_read(reg::MAGIC, 2), 0, "registers are 32 bits wide");
        assert_eq!(dev.mmio_read(reg::CONFIG, 2), 80, "the console's columns");
        assert_eq!(dev.mmio_read(reg::CONFIG + 2, 2), 24);
        assert_eq!(dev.mmio_read(reg::CONFIG + 0x80, 8), 0, "past the config space reads zero");

        // A queue beyond the device's count has no size; sizes must be a
        // power of two within the maximum.
        dev.mmio_write(reg::QUEUE_SEL, 4, 5, &mut mem);
        assert_eq!(dev.mmio_read(reg::QUEUE_NUM_MAX, 4), 0);
        dev.mmio_write(reg::QUEUE_SEL, 4, 0, &mut mem);
        assert_eq!(dev.mmio_read(reg::QUEUE_NUM_MAX, 4), 256);
        for bad in [0u64, 3, 100, 512] {
            dev.mmio_write(reg::QUEUE_NUM, 4, bad, &mut mem);
            dev.mmio_write(reg::QUEUE_READY, 4, 1, &mut mem);
            assert_eq!(dev.mmio_read(reg::QUEUE_READY, 4), 0, "size {bad} is refused");
        }

        // A legacy driver (no VERSION_1) or one that takes an unoffered
        // feature does not get FEATURES_OK.
        let want = status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK;
        dev.mmio_write(reg::STATUS, 4, u64::from(want), &mut mem);
        assert_eq!(dev.status() & status::FEATURES_OK, 0, "VERSION_1 was not accepted");
        dev.mmio_write(reg::DRIVER_FEATURES_SEL, 4, 1, &mut mem);
        dev.mmio_write(reg::DRIVER_FEATURES, 4, 1, &mut mem);
        dev.mmio_write(reg::DRIVER_FEATURES_SEL, 4, 0, &mut mem);
        dev.mmio_write(reg::DRIVER_FEATURES, 4, 1 << 7, &mut mem);
        dev.mmio_write(reg::STATUS, 4, u64::from(want), &mut mem);
        assert_eq!(dev.status() & status::FEATURES_OK, 0, "an unoffered feature");
        dev.mmio_write(reg::DRIVER_FEATURES, 4, 0, &mut mem);
        dev.mmio_write(reg::STATUS, 4, u64::from(want), &mut mem);
        assert_eq!(dev.status(), want);

        // Writing zero resets everything.
        dev.mmio_write(reg::STATUS, 4, 0, &mut mem);
        assert_eq!(dev.status(), 0);
        assert_eq!(dev.mmio_read(reg::QUEUE_READY, 4), 0);
    }

    #[test]
    fn console_carries_bytes_both_ways() {
        let mut dev = VirtioMmio::new(VirtioConsoleDevice::new());
        let mut driver = Driver::new();
        driver.init(&mut dev, 2);

        // Guest to host, a chain of two buffers.
        driver.offer(1, &[b"Linux version 6.12\n", b"agent-init: up\n"], &[]);
        assert!(driver.notify(&mut dev, 1), "the interrupt goes up");
        assert_eq!(dev.device_mut().take_output(), b"Linux version 6.12\nagent-init: up\n");
        assert!(dev.irq_pending());
        assert_eq!(dev.mmio_read(reg::INTERRUPT_STATUS, 4), u64::from(INT_USED));
        dev.mmio_write(reg::INTERRUPT_ACK, 4, u64::from(INT_USED), &mut driver.mem);
        assert!(!dev.irq_pending());
        assert!(driver.used(1).is_some());

        // Host to guest: input waits for a buffer, then fills two of them.
        dev.device_mut().push_input(b"hello guest");
        assert!(!dev.poll(&mut driver.mem), "no buffer yet: nothing to interrupt for");
        driver.offer(0, &[], &[8]);
        driver.offer(0, &[], &[8]);
        assert!(driver.notify(&mut dev, 0));
        assert_eq!(driver.used(0).unwrap().1, b"hello gu");
        assert_eq!(driver.used(0).unwrap().1, b"est");
        // An empty input takes no buffer from the guest.
        driver.offer(0, &[], &[8]);
        assert!(!driver.notify(&mut dev, 0));
        assert!(driver.used(0).is_none());
    }

    #[test]
    fn blk_reads_sectors_and_refuses_writes_when_read_only() {
        let mut image = vec![0u8; 4 * 512];
        for (i, byte) in image.iter_mut().enumerate() {
            *byte = (i / 512) as u8 + 1;
        }
        let mut dev = VirtioMmio::new(VirtioBlkDevice::new(Box::new(MemBlock(image)), true));
        assert_eq!(dev.mmio_read(reg::CONFIG, 8), 4, "capacity in sectors");
        assert_ne!(dev.mmio_read(reg::DEVICE_FEATURES, 4) & (1 << 5), 0, "read-only is announced");
        let mut driver = Driver::new();
        driver.init(&mut dev, 1);

        let header = |kind: u32, sector: u64| {
            let mut h = [0u8; 16];
            h[0..4].copy_from_slice(&kind.to_le_bytes());
            h[8..16].copy_from_slice(&sector.to_le_bytes());
            h
        };
        // Two sectors from sector 1, into split data buffers and a status.
        driver.offer(0, &[&header(BLK_T_IN, 1)], &[512, 512, 1]);
        assert!(driver.notify(&mut dev, 0));
        let (_, data) = driver.used(0).unwrap();
        assert_eq!(data.len(), 1025);
        assert!(data[..512].iter().all(|b| *b == 2) && data[512..1024].iter().all(|b| *b == 3));
        assert_eq!(data[1024], BLK_S_OK);

        // Past the end, a write to a read-only device, an unknown request:
        // each answered with a status, the data untouched.
        for (request, data, expect) in [
            (header(BLK_T_IN, 3), 1024u32, BLK_S_IOERR),
            (header(BLK_T_IN, u64::MAX), 512, BLK_S_IOERR),
            (header(BLK_T_IN, 0), 100, BLK_S_IOERR),
            (header(99, 0), 512, BLK_S_UNSUPP),
        ] {
            driver.offer(0, &[&request], &[data, 1]);
            driver.notify(&mut dev, 0);
            let (_, out) = driver.used(0).unwrap();
            assert_eq!(*out.last().unwrap(), expect, "request {request:?}");
            assert!(out[..out.len() - 1].iter().all(|b| *b == 0));
        }
        driver.offer(0, &[&header(BLK_T_OUT, 0), &[0xee; 512]], &[1]);
        driver.notify(&mut dev, 0);
        assert_eq!(driver.used(0).unwrap().1, [BLK_S_IOERR], "read-only");
        driver.offer(0, &[&header(BLK_T_GET_ID, 0)], &[20, 1]);
        driver.notify(&mut dev, 0);
        let (_, id) = driver.used(0).unwrap();
        assert!(id.starts_with(b"makepad-agent-vm") && id[20] == BLK_S_OK);

        // Writable: a write lands and reads back.
        let mut dev = VirtioMmio::new(VirtioBlkDevice::new(Box::new(MemBlock(vec![0u8; 2 * 512])), false));
        let mut driver = Driver::new();
        driver.init(&mut dev, 1);
        driver.offer(0, &[&header(BLK_T_OUT, 1), &[0xab; 512]], &[1]);
        driver.notify(&mut dev, 0);
        assert_eq!(driver.used(0).unwrap().1, [BLK_S_OK]);
        driver.offer(0, &[&header(BLK_T_IN, 1)], &[512, 1]);
        driver.notify(&mut dev, 0);
        let (_, data) = driver.used(0).unwrap();
        assert!(data[..512].iter().all(|b| *b == 0xab) && data[512] == BLK_S_OK);
    }

    fn vsock_packet(op: u16, guest_port: u32, host_port: u32, payload: &[u8], fwd_cnt: u32) -> Vec<u8> {
        let header = VsockHeader {
            src_cid: 3,
            dst_cid: VSOCK_CID_HOST,
            src_port: guest_port,
            dst_port: host_port,
            len: payload.len() as u32,
            kind: VSOCK_TYPE_STREAM,
            op,
            flags: 0,
            buf_alloc: 8192,
            fwd_cnt,
        };
        let mut out = header.encode().to_vec();
        out.extend_from_slice(payload);
        out
    }

    fn vsock_reply(data: &[u8]) -> (VsockHeader, &[u8]) {
        let mut raw = [0u8; VSOCK_HEADER];
        raw.copy_from_slice(&data[..VSOCK_HEADER]);
        (VsockHeader::decode(&raw), &data[VSOCK_HEADER..])
    }

    #[test]
    fn vsock_carries_agent_vm_proto_frames() {
        let mut dev = VirtioMmio::new(VirtioVsockDevice::new(3));
        dev.device_mut().listen(VSOCK_PORT);
        assert_eq!(dev.mmio_read(reg::CONFIG, 8), 3, "the guest's context id");
        let mut driver = Driver::new();
        driver.init(&mut dev, 3);
        let guest_port = 1024;

        // A connection to a port nobody listens on is reset.
        driver.offer(1, &[&vsock_packet(VSOCK_OP_REQUEST, guest_port, 9999, &[], 0)], &[]);
        driver.offer(0, &[], &[4096]);
        driver.notify(&mut dev, 1);
        let (header, _) = vsock_reply(&driver.used(0).unwrap().1);
        assert_eq!((header.op, header.src_port, header.dst_port), (VSOCK_OP_RST, 9999, guest_port));
        assert!(dev.device_mut().accept().is_none());

        // The guest init connects to the protocol's port.
        driver.offer(1, &[&vsock_packet(VSOCK_OP_REQUEST, guest_port, VSOCK_PORT, &[], 0)], &[]);
        driver.offer(0, &[], &[4096]);
        driver.notify(&mut dev, 1);
        let (header, _) = vsock_reply(&driver.used(0).unwrap().1);
        assert_eq!(
            (header.op, header.src_cid, header.dst_cid, header.buf_alloc),
            (VSOCK_OP_RESPONSE, VSOCK_CID_HOST, 3, HOST_BUFFER as u32)
        );
        let conn = dev.device_mut().accept().expect("the connection");
        assert_eq!(conn, VsockConnId { guest_port, host_port: VSOCK_PORT });

        // Guest to host: one protocol frame split over two packets, the
        // second with its header and payload in separate buffers.
        let frame = encode_frame(STREAM_CONTROL, &Message::ControlPong { seq: 9, uptime_ms: 250 }).unwrap();
        let (first, second) = frame.split_at(10);
        driver.offer(1, &[&vsock_packet(VSOCK_OP_RW, guest_port, VSOCK_PORT, first, 0)], &[]);
        let packet = vsock_packet(VSOCK_OP_RW, guest_port, VSOCK_PORT, second, 0);
        driver.offer(1, &[&packet[..VSOCK_HEADER], &packet[VSOCK_HEADER..]], &[]);
        driver.notify(&mut dev, 1);
        let mut decoder = FrameDecoder::new();
        decoder.push(&dev.device_mut().recv(conn, 7));
        assert_eq!(decoder.next_frame(), Ok(None), "a partial read is a partial frame");
        decoder.push(&dev.device_mut().recv(conn, usize::MAX));
        let decoded = decoder.next_frame().unwrap().unwrap();
        assert_eq!(decoded.message, Message::ControlPong { seq: 9, uptime_ms: 250 });

        // The host's read frees credit; the guest hears of it.
        driver.offer(0, &[], &[4096]);
        assert!(dev.poll(&mut driver.mem));
        let (header, _) = vsock_reply(&driver.used(0).unwrap().1);
        assert_eq!((header.op, header.fwd_cnt), (VSOCK_OP_CREDIT_UPDATE, frame.len() as u32));

        // Host to guest: a frame larger than one receive buffer goes out in
        // as many packets as the guest's buffers take.
        let spawn = Message::SpawnAgent {
            bin: "codex".into(),
            args: vec!["x".repeat(300)],
            env: Vec::new(),
            cwd: "/workspace".into(),
            cols: 120,
            rows: 40,
        };
        let frame = encode_frame(STREAM_PTY, &spawn).unwrap();
        assert!(dev.device_mut().send(conn, &frame));
        assert!(!dev.poll(&mut driver.mem), "no receive buffer: the bytes wait");
        let mut received = Vec::new();
        while received.len() < frame.len() {
            driver.offer(0, &[], &[VSOCK_HEADER as u32, 100]);
            assert!(dev.poll(&mut driver.mem));
            let (_, data) = driver.used(0).unwrap();
            let (header, payload) = vsock_reply(&data);
            assert_eq!((header.op, header.len as usize), (VSOCK_OP_RW, payload.len()));
            assert!(payload.len() <= 100);
            received.extend_from_slice(payload);
        }
        assert_eq!(dev.device().pending_out(conn), 0);
        let mut decoder = FrameDecoder::new();
        decoder.push(&received);
        assert_eq!(decoder.next_frame().unwrap().unwrap().message, spawn);

        // Credit: the guest's window (8192) bounds what is sent before it
        // reports having read.
        dev.device_mut().send(conn, &vec![7u8; 10_000]);
        let mut sent = 0;
        loop {
            driver.offer(0, &[], &[4096]);
            if !dev.poll(&mut driver.mem) {
                break;
            }
            sent += vsock_reply(&driver.used(0).unwrap().1).1.len();
        }
        assert_eq!(sent + frame.len(), 8192, "sending stops at the guest's window");
        let total = (frame.len() + sent) as u32;
        driver.offer(1, &[&vsock_packet(VSOCK_OP_CREDIT_UPDATE, guest_port, VSOCK_PORT, &[], total)], &[]);
        driver.notify(&mut dev, 1);
        let rest = vsock_reply(&driver.used(0).unwrap().1).1.len();
        assert_eq!(sent + rest, 10_000, "the rest follows the credit update");

        // The guest shuts down: the host reads what is left, then the
        // stream is gone.
        driver.offer(1, &[&vsock_packet(VSOCK_OP_RW, guest_port, VSOCK_PORT, b"bye", total)], &[]);
        driver.offer(1, &[&vsock_packet(VSOCK_OP_SHUTDOWN, guest_port, VSOCK_PORT, &[], total)], &[]);
        driver.notify(&mut dev, 1);
        assert!(dev.device().is_open(conn), "bytes are still to be read");
        assert!(!dev.device_mut().send(conn, b"too late"));
        assert_eq!(dev.device_mut().recv(conn, 100), b"bye");
        assert!(!dev.device().is_open(conn));

        // Packets for other context ids, and data for no stream, go nowhere.
        let mut foreign = vsock_packet(VSOCK_OP_REQUEST, 5, VSOCK_PORT, &[], 0);
        foreign[0] = 9;
        driver.offer(1, &[&foreign], &[]);
        driver.offer(1, &[&vsock_packet(VSOCK_OP_RW, 77, VSOCK_PORT, b"stray", 0)], &[]);
        driver.notify(&mut dev, 1);
        assert!(dev.device_mut().accept().is_none());
    }

    #[test]
    fn fs_stub_answers_every_request_with_enosys() {
        let mut dev = VirtioMmio::new(VirtioFsStub::new("workspace"));
        let mut tag = [0u8; 9];
        for (i, byte) in tag.iter_mut().enumerate() {
            *byte = dev.mmio_read(reg::CONFIG + i as u64, 1) as u8;
        }
        assert_eq!(&tag, b"workspace");
        assert_eq!(dev.mmio_read(reg::CONFIG + 9, 1), 0, "the tag is NUL-padded");
        assert_eq!(dev.mmio_read(reg::CONFIG + 36, 4), 1, "one request queue");
        let mut driver = Driver::new();
        driver.init(&mut dev, 2);

        // FUSE_INIT (opcode 26) with unique 0x1234 on the request queue.
        let mut init = [0u8; FUSE_IN_HEADER + 16];
        init[0..4].copy_from_slice(&56u32.to_le_bytes());
        init[4..8].copy_from_slice(&26u32.to_le_bytes());
        init[8..16].copy_from_slice(&0x1234u64.to_le_bytes());
        driver.offer(1, &[&init], &[80]);
        assert!(driver.notify(&mut dev, 1));
        let (_, reply) = driver.used(1).unwrap();
        assert_eq!(reply.len(), 16);
        assert_eq!(u32::from_le_bytes(reply[0..4].try_into().unwrap()), 16);
        assert_eq!(i32::from_le_bytes(reply[4..8].try_into().unwrap()), -38, "ENOSYS");
        assert_eq!(u64::from_le_bytes(reply[8..16].try_into().unwrap()), 0x1234, "the request's id");

        // A FORGET on the high-priority queue has no reply buffer.
        driver.offer(0, &[&init[..FUSE_IN_HEADER]], &[]);
        driver.notify(&mut dev, 0);
        assert_eq!(driver.used(0).unwrap().1, b"");
        assert_eq!(dev.device().refused, 2);
    }

    #[test]
    fn hostile_queues_stop_the_device_instead_of_the_host() {
        let setup = || {
            let mut dev = VirtioMmio::new(VirtioConsoleDevice::new());
            let mut driver = Driver::new();
            driver.init(&mut dev, 2);
            (dev, driver)
        };
        let desc = Driver::queue_base(1);
        let needs_reset = |dev: &VirtioMmio<VirtioConsoleDevice>| dev.status() & status::NEEDS_RESET != 0;

        // A descriptor chain that loops on itself.
        let (mut dev, mut driver) = setup();
        let head = driver.offer(1, &[b"a", b"b"], &[]);
        let second = desc + 16 * u64::from(head + 1);
        driver.mem.write(second + 12, &DESC_F_NEXT.to_le_bytes()).unwrap();
        driver.mem.write(second + 14, &head.to_le_bytes()).unwrap();
        assert!(driver.notify(&mut dev, 1), "the config interrupt reports the failure");
        assert!(needs_reset(&dev));
        assert_eq!(dev.mmio_read(reg::INTERRUPT_STATUS, 4), u64::from(INT_CONFIG));
        // The device no longer follows the queue until it is reset.
        driver.offer(1, &[b"more"], &[]);
        assert!(!driver.notify(&mut dev, 1));
        dev.mmio_write(reg::STATUS, 4, u64::from(status::ACKNOWLEDGE), &mut driver.mem);
        assert!(needs_reset(&dev), "only a reset clears it");
        dev.mmio_write(reg::STATUS, 4, 0, &mut driver.mem);
        assert!(!needs_reset(&dev));

        // A buffer outside guest RAM, a next index beyond the queue, an
        // indirect descriptor, a readable buffer after a writable one.
        let break_it: [&dyn Fn(&mut Driver, u16); 4] = [
            &|driver, head| driver.mem.write(desc + 16 * u64::from(head), &0xdead_0000_0000u64.to_le_bytes()).unwrap(),
            &|driver, head| {
                let entry = desc + 16 * u64::from(head);
                driver.mem.write(entry + 12, &DESC_F_NEXT.to_le_bytes()).unwrap();
                driver.mem.write(entry + 14, &999u16.to_le_bytes()).unwrap();
            },
            &|driver, head| driver.mem.write(desc + 16 * u64::from(head) + 12, &DESC_F_INDIRECT.to_le_bytes()).unwrap(),
            &|driver, head| {
                driver.mem.write(desc + 16 * u64::from(head) + 12, &(DESC_F_WRITE | DESC_F_NEXT).to_le_bytes()).unwrap()
            },
        ];
        for (case, break_it) in break_it.iter().enumerate() {
            let (mut dev, mut driver) = setup();
            let head = driver.offer(1, &[b"x", b"y"], &[]);
            break_it(&mut driver, head);
            driver.notify(&mut dev, 1);
            assert!(needs_reset(&dev), "case {case}");
            assert_eq!(dev.device_mut().take_output().len(), 0, "case {case}: nothing was consumed");
        }

        // Rings placed outside RAM altogether.
        let mut dev = VirtioMmio::new(VirtioConsoleDevice::new());
        let mut driver = Driver::new();
        driver.init(&mut dev, 2);
        dev.mmio_write(reg::STATUS, 4, 0, &mut driver.mem);
        let st = status::ACKNOWLEDGE | status::DRIVER;
        dev.mmio_write(reg::STATUS, 4, u64::from(st), &mut driver.mem);
        dev.mmio_write(reg::DRIVER_FEATURES_SEL, 4, 1, &mut driver.mem);
        dev.mmio_write(reg::DRIVER_FEATURES, 4, 1, &mut driver.mem);
        dev.mmio_write(reg::QUEUE_SEL, 4, 1, &mut driver.mem);
        dev.mmio_write(reg::QUEUE_NUM, 4, 8, &mut driver.mem);
        dev.mmio_write(reg::QUEUE_DRIVER_HIGH, 4, 0xffff_ffff, &mut driver.mem);
        dev.mmio_write(reg::QUEUE_READY, 4, 1, &mut driver.mem);
        dev.mmio_write(reg::STATUS, 4, u64::from(st | status::FEATURES_OK | status::DRIVER_OK), &mut driver.mem);
        assert!(driver.notify(&mut dev, 1));
        assert!(needs_reset(&dev));

        // Guest memory itself refuses what lies outside it.
        let mut mem = VecGuestMem::new(RAM_BASE, 16);
        assert_eq!(mem.write(RAM_BASE + 10, &[0; 8]), Err(MemFault { gpa: RAM_BASE + 10, len: 8 }));
        assert!(mem.read(RAM_BASE - 1, &mut [0; 1]).is_err());
        assert!(mem.read(u64::MAX, &mut [0; 2]).is_err());
        assert!(mem.write(RAM_BASE + 8, &[1; 8]).is_ok());
    }

    /// A vCPU that plays back a list of exits and records what it is told.
    struct ScriptedVcpu {
        exits: VecDeque<HypervisorExit>,
        irqs: Vec<(u32, bool)>,
    }

    impl Vcpu for ScriptedVcpu {
        fn run(&mut self) -> HypervisorExit {
            self.exits.pop_front().unwrap_or(HypervisorExit::Shutdown)
        }
        fn set_irq(&mut self, irq: u32, level: bool) {
            self.irqs.push((irq, level));
        }
    }

    #[test]
    fn vmm_dispatches_exits_to_devices_and_drives_interrupt_lines() {
        const CONSOLE: u64 = 0x0a00_0000;
        const VSOCK: u64 = 0x0a00_0200;
        let mut vmm = MicroVmVmm::new();
        assert_eq!(vmm.add_device(CONSOLE, 32, Box::new(VirtioMmio::new(VirtioConsoleDevice::new()))), Some(0));
        assert_eq!(vmm.add_device(VSOCK, 33, Box::new(VirtioMmio::new(VirtioVsockDevice::new(3)))), Some(1));
        let overlapping = Box::new(VirtioMmio::new(VirtioFsStub::new("workspace")));
        assert_eq!(vmm.add_device(CONSOLE + 0x100, 34, overlapping), None, "ranges may not overlap");
        assert_eq!(vmm.layout(), [(CONSOLE, 32), (VSOCK, 33)]);

        let mut mem = VecGuestMem::new(RAM_BASE, RAM_SIZE);
        let read = |gpa| HypervisorExit::MmioRead { gpa, size: 4 };
        assert_eq!(vmm.handle_exit(read(CONSOLE + reg::MAGIC), &mut mem), ExitAction::ResumeWithValue(0x7472_6976));
        assert_eq!(vmm.handle_exit(read(CONSOLE + reg::DEVICE_ID), &mut mem), ExitAction::ResumeWithValue(3));
        assert_eq!(vmm.handle_exit(read(VSOCK + reg::DEVICE_ID), &mut mem), ExitAction::ResumeWithValue(19));
        assert_eq!(
            vmm.handle_exit(read(0x0b00_0000), &mut mem),
            ExitAction::Stop(StopReason::BadAccess { gpa: 0x0b00_0000 })
        );
        assert_eq!(vmm.handle_exit(HypervisorExit::Halt, &mut mem), ExitAction::WaitForInterrupt);
        assert_eq!(
            vmm.handle_exit(HypervisorExit::Unhandled { reason: 48 }, &mut mem),
            ExitAction::Stop(StopReason::Unhandled { reason: 48 })
        );

        // The run loop: a guest that brings the console up through MMIO
        // exits, prints a line, acknowledges the interrupt and powers off.
        let mut driver = Driver::new();
        let mut exits = VecDeque::new();
        {
            // Record the driver's register writes as the exits a guest
            // would take, by running it against a recording device.
            struct Recorder<'a>(&'a mut VecDeque<HypervisorExit>, VirtioMmio<VirtioConsoleDevice>);
            impl MmioDevice for Recorder<'_> {
                fn mmio_read(&mut self, offset: u64, size: u8) -> u64 {
                    self.1.mmio_read(offset, size)
                }
                fn mmio_write(&mut self, offset: u64, size: u8, value: u64, mem: &mut dyn GuestMem) -> bool {
                    self.0.push_back(HypervisorExit::MmioWrite { gpa: CONSOLE + offset, size, value });
                    self.1.mmio_write(offset, size, value, mem)
                }
                fn poll(&mut self, _mem: &mut dyn GuestMem) -> bool {
                    false
                }
                fn irq_pending(&self) -> bool {
                    false
                }
            }
            let mut recorder = Recorder(&mut exits, VirtioMmio::new(VirtioConsoleDevice::new()));
            driver.init(&mut recorder, 2);
            driver.offer(1, &[b"booted\n"], &[]);
            driver.notify(&mut recorder, 1);
        }
        let setup_exits = exits.len();
        exits.push_back(HypervisorExit::Halt);
        exits.push_back(HypervisorExit::MmioWrite { gpa: CONSOLE + reg::INTERRUPT_ACK, size: 4, value: 1 });
        let mut vcpu = ScriptedVcpu { exits, irqs: Vec::new() };
        for _ in 0..setup_exits {
            assert_eq!(vmm.run_once(&mut vcpu, &mut driver.mem), ExitAction::Resume);
        }
        assert_eq!(vcpu.irqs, [(32, true)], "the console's line went up once, on the notify");
        assert_eq!(vmm.run_once(&mut vcpu, &mut driver.mem), ExitAction::WaitForInterrupt);
        assert_eq!(vmm.run_once(&mut vcpu, &mut driver.mem), ExitAction::Resume);
        assert_eq!(vcpu.irqs, [(32, true), (32, false)], "and down on the acknowledge");
        assert_eq!(vmm.run_once(&mut vcpu, &mut driver.mem), ExitAction::Stop(StopReason::GuestShutdown));
    }
}
