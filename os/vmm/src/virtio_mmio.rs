//! VirtIO over MMIO (version 2, VirtIO 1.2 §4.2) with split virtqueues: the transport every
//! device of this VMM sits behind.
//!
//! Ported from the agent VM's device model (`libs/agent_vm/src/hv_virtio.rs`) onto
//! [`GuestMemory`]. The guest is untrusted: every address, length and index it puts in a
//! queue is checked, a chain is bounded by the queue size (a longer one is a loop), and a
//! queue the guest broke marks the device `NEEDS_RESET` instead of being followed.
//!
//! Slots sit at `VIRTIO_MMIO_BASE + n * 4 KiB` with GSI `5 + n` ([`DeviceSlot`]); the guest
//! learns them from `virtio_mmio.device=4K@<gpa>:<gsi>` on its command line.

use crate::guest_mem::{GuestMemory, MemFault, VIRTIO_MMIO_BASE, VIRTIO_MMIO_STRIDE};
use crate::snapshot::{save_count, SaveState, SnapError, StateReader};

/// Why a queue could not be served. The device then needs a reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueError {
    /// A ring or a buffer lies outside guest RAM.
    Mem(MemFault),
    /// A descriptor index beyond the queue, a chain longer than it (a loop), a readable
    /// buffer after a writable one, or an available index ahead by more than the queue.
    BadChain,
    /// An indirect descriptor: a feature no device here offers.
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
pub const QUEUE_MAX_SIZE: u16 = 256;

/// One buffer of a descriptor chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub gpa: u64,
    pub len: u32,
}

/// A request the driver made available: the buffers the device reads, then those it writes.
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

crate::snapshot::state_fields!(Virtqueue { size, ready, desc, avail, used, next_avail, next_used });

impl Virtqueue {
    fn valid_size(size: u32, max: u16) -> bool {
        size.is_power_of_two() && size <= u32::from(max)
    }

    /// Whether the driver made a chain available that was not taken yet.
    pub fn has_available(&self, mem: &GuestMemory) -> Result<bool, QueueError> {
        if !self.ready || self.size == 0 {
            return Ok(false);
        }
        let avail_idx = mem.read_u16(self.avail.wrapping_add(2))?;
        // The driver can be at most a whole ring ahead of the device.
        if avail_idx.wrapping_sub(self.next_avail) > self.size {
            return Err(QueueError::BadChain);
        }
        Ok(avail_idx != self.next_avail)
    }

    /// Takes the next available chain.
    pub fn pop(&mut self, mem: &GuestMemory) -> Result<Option<DescChain>, QueueError> {
        if !self.has_available(mem)? {
            return Ok(None);
        }
        let slot = u64::from(self.next_avail % self.size);
        let head = mem.read_u16(self.avail.wrapping_add(4 + 2 * slot))?;
        let mut chain = DescChain { head, readable: Vec::new(), writable: Vec::new() };
        let mut index = head;
        // A chain has at most `size` descriptors: more means a loop.
        for _ in 0..self.size {
            if index >= self.size {
                return Err(QueueError::BadChain);
            }
            let entry = self.desc.wrapping_add(16 * u64::from(index));
            let segment = Segment { gpa: mem.read_u64(entry)?, len: mem.read_u32(entry.wrapping_add(8))? };
            let flags = mem.read_u16(entry.wrapping_add(12))?;
            if flags & DESC_F_INDIRECT != 0 {
                return Err(QueueError::Indirect);
            }
            if flags & DESC_F_WRITE != 0 {
                chain.writable.push(segment);
            } else if chain.writable.is_empty() {
                chain.readable.push(segment);
            } else {
                return Err(QueueError::BadChain);
            }
            if flags & DESC_F_NEXT == 0 {
                self.next_avail = self.next_avail.wrapping_add(1);
                return Ok(Some(chain));
            }
            index = mem.read_u16(entry.wrapping_add(14))?;
        }
        Err(QueueError::BadChain)
    }

    /// Returns a chain to the driver with the bytes written into it.
    pub fn push_used(&mut self, mem: &mut GuestMemory, head: u16, written: u32) -> Result<(), QueueError> {
        let slot = u64::from(self.next_used % self.size.max(1));
        let entry = self.used.wrapping_add(4 + 8 * slot);
        mem.write_u32(entry, u32::from(head))?;
        mem.write_u32(entry.wrapping_add(4), written)?;
        self.next_used = self.next_used.wrapping_add(1);
        mem.write_u16(self.used.wrapping_add(2), self.next_used)?;
        Ok(())
    }
}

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

    /// Fills `buf` from the chain; the bytes read (fewer only at the chain's end).
    pub fn read(&mut self, mem: &GuestMemory, buf: &mut [u8]) -> Result<usize, QueueError> {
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
            mem.read_bytes(segment.gpa.wrapping_add(u64::from(self.offset)), &mut buf[done..done + take])?;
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

    /// Writes `data` into the chain; the bytes written (fewer only when the chain is full).
    pub fn write(&mut self, mem: &mut GuestMemory, data: &[u8]) -> Result<usize, QueueError> {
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
            mem.write_bytes(segment.gpa.wrapping_add(u64::from(self.offset)), &data[done..done + take])?;
            self.offset += take as u32;
            self.written = self.written.saturating_add(take as u32);
            done += take;
        }
        Ok(done)
    }
}

/// Register offsets of a VirtIO-MMIO device (VirtIO 1.2 §4.2.2).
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

/// Bits of the device status register.
pub mod status {
    pub const ACKNOWLEDGE: u32 = 1;
    pub const DRIVER: u32 = 2;
    pub const DRIVER_OK: u32 = 4;
    pub const FEATURES_OK: u32 = 8;
    pub const NEEDS_RESET: u32 = 64;
    pub const FAILED: u32 = 128;
}

pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
/// Interrupt status: a used buffer.
pub const INT_USED: u32 = 1;
/// Interrupt status: a configuration change (also raised with `NEEDS_RESET`).
pub const INT_CONFIG: u32 = 2;

pub const VIRTIO_ID_NET: u32 = 1;
pub const VIRTIO_ID_BLOCK: u32 = 2;
pub const VIRTIO_ID_CONSOLE: u32 = 3;
pub const VIRTIO_ID_VSOCK: u32 = 19;
pub const VIRTIO_ID_FS: u32 = 26;

/// The fixed slot of each device (plan §2.3): its MMIO window and GSI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceSlot {
    Vsock = 0,
    Console = 1,
    BlkRoot = 2,
    BlkData = 3,
    Fs = 4,
    Net = 5,
    // Slot 6 is reserved for window input on x86 and PCI INTx on ARM.
    LeaseFs = 7,
    /// Only where the hypervisor has a [`crate::RamControl`].
    Balloon = 8,
    /// A disk for the guest's swap. After the others, so that those keep their names.
    BlkSwap = 9,
}

impl DeviceSlot {
    pub const ALL: [DeviceSlot; 9] = [Self::Vsock, Self::Console, Self::BlkRoot, Self::BlkData, Self::Fs, Self::Net, Self::LeaseFs, Self::Balloon, Self::BlkSwap];
    pub const FIRST_GSI: u32 = 5;

    pub const fn gpa(self) -> u64 {
        VIRTIO_MMIO_BASE + self as u64 * VIRTIO_MMIO_STRIDE
    }

    pub const fn gsi(self) -> u32 {
        Self::FIRST_GSI + self as u32
    }

    /// Fixed device slots can have holes reserved for other controllers.
    pub(crate) fn from_offset(offset: u64) -> Option<(Self, u64)> {
        let index = offset / VIRTIO_MMIO_STRIDE;
        let slot = Self::ALL.into_iter().find(|&slot| slot as u64 == index)?;
        Some((slot, offset % VIRTIO_MMIO_STRIDE))
    }

    /// The slot whose window holds `gpa`, with the offset into it.
    pub fn at(gpa: u64) -> Option<(DeviceSlot, u64)> {
        Self::from_offset(gpa.checked_sub(VIRTIO_MMIO_BASE)?)
    }
}

/// A device behind the MMIO transport.
pub trait VirtioDevice {
    fn device_id(&self) -> u32;
    /// The device's own feature bits; the transport adds `VERSION_1`.
    fn features(&self) -> u64;
    fn queue_count(&self) -> usize;
    fn queue_max_size(&self) -> u16 {
        QUEUE_MAX_SIZE
    }
    /// Reads the device configuration space at `offset`.
    fn read_config(&self, offset: u64, data: &mut [u8]);
    /// The driver writes a field of the configuration space. Most have none it may write.
    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}
    /// Whether the host changed the configuration since the last call, which interrupts the driver.
    fn take_config_change(&mut self) -> bool {
        false
    }
    /// Serves every queue. `true` when a buffer went back to the driver.
    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut GuestMemory) -> Result<bool, QueueError>;
    /// Forgets everything the driver set up.
    fn reset(&mut self);
}

/// Copies `data[offset..]` into `out`, zero beyond the end: a configuration read of any width.
pub fn config_bytes(data: &[u8], offset: u64, out: &mut [u8]) {
    for (i, byte) in out.iter_mut().enumerate() {
        let index = usize::try_from(offset).ok().and_then(|o| o.checked_add(i));
        *byte = index.and_then(|index| data.get(index)).copied().unwrap_or(0);
    }
}

/// What the machine needs of a device in an MMIO slot.
pub trait MmioDevice {
    fn mmio_read(&mut self, offset: u64, size: u8) -> u64;
    /// A guest write. `true` when the interrupt line went up.
    fn mmio_write(&mut self, offset: u64, size: u8, value: u64, mem: &mut GuestMemory) -> bool;
    /// Lets the device place data that arrived from the host side. `true` when the interrupt
    /// line went up.
    fn poll(&mut self, mem: &mut GuestMemory) -> bool;
    /// The level of the device's interrupt line.
    fn irq_pending(&self) -> bool;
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

impl<D: VirtioDevice + SaveState> SaveState for VirtioMmio<D> {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        self.status.save(out)?;
        self.device_features_sel.save(out)?;
        self.driver_features_sel.save(out)?;
        self.driver_features.save(out)?;
        self.queue_sel.save(out)?;
        self.interrupt_status.save(out)?;
        save_count(out, self.queues.len())?;
        for queue in &self.queues {
            queue.save(out)?;
        }
        self.device.save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.status.load(r)?;
        self.device_features_sel.load(r)?;
        self.driver_features_sel.load(r)?;
        self.driver_features.load(r)?;
        self.queue_sel.load(r)?;
        self.interrupt_status.load(r)?;
        if self.interrupt_status & !(INT_USED | INT_CONFIG) != 0 {
            return Err(SnapError::Invalid);
        }
        if r.count(self.queues.len())? != self.queues.len() {
            return Err(SnapError::Layout);
        }
        let max = self.device.queue_max_size().min(QUEUE_MAX_SIZE);
        for queue in &mut self.queues {
            queue.load(r)?;
            if (queue.ready || queue.size != 0) && !Virtqueue::valid_size(u32::from(queue.size), max) {
                return Err(SnapError::Invalid);
            }
        }
        self.device.load(r)
    }
}

impl<D: VirtioDevice> VirtioMmio<D> {
    pub fn new(device: D) -> Self {
        let queues = vec![Virtqueue::default(); device.queue_count()];
        Self { device, status: 0, device_features_sel: 0, driver_features_sel: 0, driver_features: 0, queue_sel: 0, queues, interrupt_status: 0 }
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

    /// A queue the driver is still setting up (address registers only change then).
    fn setup_queue(&mut self) -> Option<&mut Virtqueue> {
        self.selected_queue().filter(|q| !q.ready)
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

    /// Serves the queues if the driver is up. `true` when the interrupt line went up.
    fn service(&mut self, mem: &mut GuestMemory) -> bool {
        if self.status & status::DRIVER_OK == 0 || self.status & status::NEEDS_RESET != 0 {
            return false;
        }
        let changed = self.device.take_config_change();
        if changed {
            self.interrupt_status |= INT_CONFIG;
        }
        match self.device.process(&mut self.queues, mem) {
            Ok(false) => changed,
            Ok(true) => {
                self.interrupt_status |= INT_USED;
                true
            }
            Err(_) => {
                // A queue that cannot be followed: stop touching guest memory, ask for a reset.
                self.status |= status::NEEDS_RESET;
                self.interrupt_status |= INT_CONFIG;
                true
            }
        }
    }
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
        let queue = self.queues.get(self.queue_sel as usize);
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
            reg::QUEUE_NUM_MAX => queue.map_or(0, |_| u32::from(self.device.queue_max_size())),
            reg::QUEUE_READY => queue.map_or(0, |q| u32::from(q.ready)),
            reg::INTERRUPT_STATUS => self.interrupt_status,
            reg::STATUS => self.status,
            _ => 0,
        };
        u64::from(value)
    }

    fn mmio_write(&mut self, offset: u64, size: u8, value: u64, mem: &mut GuestMemory) -> bool {
        if offset >= reg::CONFIG {
            self.device.write_config(offset - reg::CONFIG, &value.to_le_bytes()[..(size as usize).min(8)]);
            return false;
        }
        // Registers are 32 bits wide.
        if size != 4 {
            return false;
        }
        let value = value as u32;
        let max = self.device.queue_max_size();
        let low = |addr: &mut u64| *addr = (*addr & !0xffff_ffff) | u64::from(value);
        let high = |addr: &mut u64| *addr = (*addr & 0xffff_ffff) | (u64::from(value) << 32);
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
                if let Some(queue) = self.setup_queue() {
                    queue.size = if Virtqueue::valid_size(value, max) { value as u16 } else { 0 };
                }
            }
            reg::QUEUE_READY => {
                if let Some(queue) = self.selected_queue() {
                    queue.ready = value & 1 != 0 && queue.size != 0;
                }
            }
            reg::QUEUE_DESC_LOW => self.setup_queue().map_or((), |q| low(&mut q.desc)),
            reg::QUEUE_DESC_HIGH => self.setup_queue().map_or((), |q| high(&mut q.desc)),
            reg::QUEUE_DRIVER_LOW => self.setup_queue().map_or((), |q| low(&mut q.avail)),
            reg::QUEUE_DRIVER_HIGH => self.setup_queue().map_or((), |q| high(&mut q.avail)),
            reg::QUEUE_DEVICE_LOW => self.setup_queue().map_or((), |q| low(&mut q.used)),
            reg::QUEUE_DEVICE_HIGH => self.setup_queue().map_or((), |q| high(&mut q.used)),
            reg::QUEUE_NOTIFY => return self.service(mem),
            reg::INTERRUPT_ACK => self.interrupt_status &= !value,
            reg::STATUS => {
                if value == 0 {
                    self.reset();
                } else {
                    let mut next = value;
                    // The driver may only accept what was offered, and must accept VERSION_1.
                    let acceptable = self.driver_features & !self.offered_features() == 0 && self.driver_features & VIRTIO_F_VERSION_1 != 0;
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

    fn poll(&mut self, mem: &mut GuestMemory) -> bool {
        self.service(mem)
    }

    fn irq_pending(&self) -> bool {
        self.interrupt_status != 0
    }
}

/// The guest driver's side of a queue, for device tests: lays out the rings in guest RAM,
/// configures the transport and makes chains available.
#[cfg(test)]
pub(crate) mod test_driver {
    use super::*;

    pub const QSIZE: u16 = 16;

    pub struct TestQueue {
        pub desc: u64,
        pub avail: u64,
        pub used: u64,
        next_desc: u16,
        avail_idx: u16,
        used_seen: u16,
    }

    impl TestQueue {
        /// Rings for queue `index` at `base` (desc, then avail, then used, 4 KiB apart).
        pub fn new(base: u64) -> Self {
            Self { desc: base, avail: base + 0x1000, used: base + 0x2000, next_desc: 0, avail_idx: 0, used_seen: 0 }
        }

        /// Writes a chain of `(gpa, len, device_writable)` buffers and makes it available.
        pub fn push(&mut self, mem: &mut GuestMemory, buffers: &[(u64, u32, bool)]) -> u16 {
            let head = self.next_desc;
            for (i, &(gpa, len, writable)) in buffers.iter().enumerate() {
                let index = (self.next_desc + i as u16) % QSIZE;
                let entry = self.desc + 16 * u64::from(index);
                let last = i + 1 == buffers.len();
                let flags = if writable { DESC_F_WRITE } else { 0 } | if last { 0 } else { DESC_F_NEXT };
                mem.write_u64(entry, gpa).unwrap();
                mem.write_u32(entry + 8, len).unwrap();
                mem.write_u16(entry + 12, flags).unwrap();
                mem.write_u16(entry + 14, (index + 1) % QSIZE).unwrap();
            }
            self.next_desc = (self.next_desc + buffers.len() as u16) % QSIZE;
            self.publish(mem, head);
            head
        }

        /// Puts descriptor `head` in the available ring as it is.
        pub fn publish(&mut self, mem: &mut GuestMemory, head: u16) {
            mem.write_u16(self.avail + 4 + 2 * u64::from(self.avail_idx % QSIZE), head).unwrap();
            self.avail_idx = self.avail_idx.wrapping_add(1);
            mem.write_u16(self.avail + 2, self.avail_idx).unwrap();
        }

        /// The next chain the device returned: its head and the bytes written.
        pub fn pop_used(&mut self, mem: &GuestMemory) -> Option<(u16, u32)> {
            if mem.read_u16(self.used + 2).unwrap() == self.used_seen {
                return None;
            }
            let entry = self.used + 4 + 8 * u64::from(self.used_seen % QSIZE);
            self.used_seen = self.used_seen.wrapping_add(1);
            Some((mem.read_u32(entry).unwrap() as u16, mem.read_u32(entry + 4).unwrap()))
        }
    }

    /// Negotiates `VERSION_1` and the device's features, sets up one [`TestQueue`] per
    /// queue (at `rings + i * 0x4000`) and sets `DRIVER_OK`.
    pub fn bring_up(dev: &mut dyn MmioDevice, mem: &mut GuestMemory, queues: usize, rings: u64) -> Vec<TestQueue> {
        assert_eq!(dev.mmio_read(reg::MAGIC, 4) as u32, MMIO_MAGIC);
        let wr = |dev: &mut dyn MmioDevice, mem: &mut GuestMemory, r: u64, v: u64| dev.mmio_write(r, 4, v, mem);
        wr(dev, mem, reg::STATUS, u64::from(status::ACKNOWLEDGE | status::DRIVER));
        wr(dev, mem, reg::DEVICE_FEATURES_SEL, 0);
        let lo = dev.mmio_read(reg::DEVICE_FEATURES, 4);
        wr(dev, mem, reg::DEVICE_FEATURES_SEL, 1);
        let hi = dev.mmio_read(reg::DEVICE_FEATURES, 4);
        wr(dev, mem, reg::DEVICE_FEATURES_SEL, 0);
        wr(dev, mem, reg::DRIVER_FEATURES_SEL, 0);
        wr(dev, mem, reg::DRIVER_FEATURES, lo);
        wr(dev, mem, reg::DRIVER_FEATURES_SEL, 1);
        wr(dev, mem, reg::DRIVER_FEATURES, hi);
        wr(dev, mem, reg::STATUS, u64::from(status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK));
        assert_ne!(dev.mmio_read(reg::STATUS, 4) as u32 & status::FEATURES_OK, 0, "features accepted");
        let mut out = Vec::new();
        for i in 0..queues {
            let q = TestQueue::new(rings + i as u64 * 0x4000);
            wr(dev, mem, reg::QUEUE_SEL, i as u64);
            wr(dev, mem, reg::QUEUE_NUM, u64::from(QSIZE));
            for (lo_reg, addr) in [(reg::QUEUE_DESC_LOW, q.desc), (reg::QUEUE_DRIVER_LOW, q.avail), (reg::QUEUE_DEVICE_LOW, q.used)] {
                wr(dev, mem, lo_reg, addr & 0xffff_ffff);
                wr(dev, mem, lo_reg + 4, addr >> 32);
            }
            wr(dev, mem, reg::QUEUE_READY, 1);
            out.push(q);
        }
        wr(dev, mem, reg::STATUS, u64::from(status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK | status::DRIVER_OK));
        out
    }

    pub fn notify(dev: &mut dyn MmioDevice, mem: &mut GuestMemory, queue: u64) -> bool {
        dev.mmio_write(reg::QUEUE_NOTIFY, 4, queue, mem)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::test_driver::{bring_up, notify};
    use crate::virtio_console::VirtioConsoleDevice;

    #[test]
    fn snapshot_continues_at_next_available_and_used_ring_slots() {
        let mut mem = GuestMemory::new();
        mem.add_slot(0, Box::new(vec![0u8; 0x10000])).unwrap();
        let mut dev = VirtioMmio::new(VirtioConsoleDevice::new());
        let mut tx = bring_up(&mut dev, &mut mem, 2, 0x1000).remove(1);
        dev.mmio_write(reg::DEVICE_FEATURES_SEL, 4, 1, &mut mem);
        mem.write_bytes(0x9000, b"abc").unwrap();
        for i in 0..2 {
            let head = tx.push(&mut mem, &[(0x9000 + i, 1, false)]);
            assert!(notify(&mut dev, &mut mem, 1));
            assert_eq!(tx.pop_used(&mem), Some((head, 0)));
        }
        let pending = tx.push(&mut mem, &[(0x9002, 1, false)]);
        let mut restored = VirtioMmio::new(VirtioConsoleDevice::new());
        crate::snapshot::round_trip(&dev, &mut restored);
        assert!(restored.irq_pending());
        assert_eq!(restored.mmio_read(reg::DEVICE_FEATURES, 4), 1);
        assert!(notify(&mut restored, &mut mem, 1));
        assert_eq!(tx.pop_used(&mem), Some((pending, 0)));
        assert_eq!(tx.pop_used(&mem), None);
        assert_eq!(restored.device_mut().take_output(), b"abc");
    }

    #[test]
    fn snapshot_refuses_impossible_queue_sizes() {
        let mut dev = VirtioMmio::new(VirtioConsoleDevice::new());
        for size in [0, 3, QUEUE_MAX_SIZE * 2] {
            dev.queues[0].ready = true;
            dev.queues[0].size = size;
            let mut bytes = Vec::new();
            dev.save(&mut bytes).unwrap();
            let mut restored = VirtioMmio::new(VirtioConsoleDevice::new());
            assert_eq!(restored.load(&mut StateReader::new(&bytes)), Err(SnapError::Invalid));
        }
    }

    #[test]
    fn snapshot_checks_queue_count_against_attached_device() {
        let mut dev = VirtioMmio::new(VirtioConsoleDevice::new());
        dev.queues.truncate(1);
        let mut bytes = Vec::new();
        dev.save(&mut bytes).unwrap();
        let mut restored = VirtioMmio::new(VirtioConsoleDevice::new());
        assert_eq!(restored.load(&mut StateReader::new(&bytes)), Err(SnapError::Layout));
    }
}
