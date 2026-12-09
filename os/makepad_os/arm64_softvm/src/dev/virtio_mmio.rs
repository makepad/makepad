//! VirtIO over MMIO (version 2, VirtIO 1.2 §4.2) with split virtqueues, over
//! `GuestRam`. Ported from `os/makepad_os/vmm/src/virtio_mmio.rs` to `no_std`.
//!
//! The guest is untrusted: every ring extent, descriptor index and buffer it
//! names is checked against RAM before use, a chain may not revisit a
//! descriptor, and a queue the guest broke sets `NEEDS_RESET`, raises
//! `INT_CONFIG` and is audited instead of being followed. Nothing is served
//! again until the driver resets the device (`STATUS = 0`). The status
//! register follows the modern sequence: the driver only adds bits, features
//! freeze at `FEATURES_OK`, `DRIVER_OK` needs accepted features, setting
//! `FAILED` clears `DRIVER_OK`, `NEEDS_RESET` stays set until `STATUS = 0`,
//! and only a live device (`FEATURES_OK | DRIVER_OK`, no `NEEDS_RESET` or
//! `FAILED`) moves data.
//!
//! A guest `QUEUE_NOTIFY` of a ready queue only marks the slot: the queues are
//! served from `SoftVm::sync_irqs` (or the host's `poll_virtio`), which has
//! RAM, the audit ring and the virtual wall clock at hand. Each chain costs
//! [`chain_cost`] budget units; one service of the whole bus takes at most
//! [`MAX_CHAINS_PER_POLL`] chains and starts none once less than
//! `chain_cost(0)` of the caller's budget is left (see [`ChainPoll`]).
pub use super::virtio_chain::{ChainPoll, ChainReader, ChainWriter, ProcessOutcome, Segment};
use super::virtio_chain::{prepare_range, store_prepared};
use crate::{
    audit::{reason, AuditEvent, VmAuditRing},
    GuestRam, SoftVmError,
};
use alloc::{vec, vec::Vec};

pub const DESC_F_NEXT: u16 = 1;
pub const DESC_F_WRITE: u16 = 2;
pub const DESC_F_INDIRECT: u16 = 4;
pub const VRING_AVAIL_F_NO_INTERRUPT: u16 = 1;
pub const QUEUE_MAX_SIZE: u16 = 256;
pub const MAX_CHAINS_PER_POLL: usize = 64;

/// `"virt"`, little-endian.
pub const MMIO_MAGIC: u32 = 0x7472_6976;
pub const MMIO_VERSION: u32 = 2;
/// `"MPAD"`.
pub const MMIO_VENDOR: u32 = 0x4441_504d;
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
pub const VIRTIO_ID_CONSOLE: u32 = 3;
pub const VIRTIO_ID_FS: u32 = 26;
/// Interrupt status: a used buffer.
pub const INT_USED: u32 = 1;
/// Interrupt status: a configuration change (also raised with `NEEDS_RESET`).
pub const INT_CONFIG: u32 = 2;

/// Budget units one chain costs: a fixed part plus one unit per 64 bytes moved.
pub const fn chain_cost(bytes: u64) -> u64 {
    128 + bytes / 64
}

/// Register offsets (VirtIO 1.2 §4.2.2).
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
    pub const SHM_SEL: u64 = 0x0ac;
    pub const SHM_LEN_LOW: u64 = 0x0b0;
    pub const SHM_LEN_HIGH: u64 = 0x0b4;
    pub const SHM_BASE_LOW: u64 = 0x0b8;
    pub const SHM_BASE_HIGH: u64 = 0x0bc;
    pub const CONFIG_GENERATION: u64 = 0x0fc;
    pub const CONFIG: u64 = 0x100;
}

/// Bits of the device status register.
pub mod status {
    pub const ACKNOWLEDGE: u32 = 1;
    pub const DRIVER: u32 = 2;
    pub const DRIVER_OK: u32 = 4;
    pub const FEATURES_OK: u32 = 8;
    pub const NEEDS_RESET: u32 = 64;
    pub const FAILED: u32 = 128;
    /// The bits a driver may set; `NEEDS_RESET` is the device's.
    pub const DRIVER_SET: u32 = ACKNOWLEDGE | DRIVER | DRIVER_OK | FEATURES_OK | FAILED;
    /// Features accepted and the driver up: data may move.
    pub const LIVE: u32 = FEATURES_OK | DRIVER_OK;
}

/// Why a queue could not be served. The device then needs a reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueError {
    /// A ring or a buffer lies outside guest RAM.
    Mem,
    /// A descriptor loop or index beyond the queue, a readable buffer after a
    /// writable one, a misaligned ring, or an available index ahead by more
    /// than the queue size.
    BadChain,
    /// An indirect descriptor.
    Indirect,
    /// A host allocation failed.
    OutOfMemory,
}

impl QueueError {
    pub const fn audit_reason(self) -> u8 {
        match self {
            QueueError::Mem => reason::QUEUE_MEM,
            QueueError::BadChain => reason::BAD_CHAIN,
            QueueError::Indirect => reason::INDIRECT,
            QueueError::OutOfMemory => reason::OUT_OF_MEMORY,
        }
    }
}

impl From<SoftVmError> for QueueError {
    fn from(err: SoftVmError) -> Self {
        match err {
            SoftVmError::OutOfMemory => QueueError::OutOfMemory,
            _ => QueueError::Mem,
        }
    }
}

/// A chain the driver made available: the buffers the device reads, then those it writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DescChain {
    pub head: u16,
    pub readable: Vec<Segment>,
    pub writable: Vec<Segment>,
}

/// One split virtqueue as the driver configured it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Virtqueue {
    pub size: u16,
    pub ready: bool,
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
    next_avail: u16,
    next_used: u16,
    /// A chain was popped and not yet returned: `unpop` may give it back once.
    can_unpop: bool,
    /// Bumped whenever the driver stops the queue or changes its setup (and
    /// on every reset or restore): work a device keeps in flight across
    /// services belongs to the generation it was popped in.
    generation: u64,
}

fn ring_extents(size: u16) -> [usize; 3] {
    let n = usize::from(size);
    [16 * n, 4 + 2 * n, 4 + 8 * n]
}

impl Virtqueue {
    /// Rings aligned as VirtIO requires (desc 16, avail 2, used 4) and wholly in RAM.
    fn check_rings(&self, ram: &GuestRam) -> Result<(), QueueError> {
        if self.desc & 15 != 0 || self.avail & 1 != 0 || self.used & 3 != 0 {
            return Err(QueueError::BadChain);
        }
        let [d, a, u] = ring_extents(self.size);
        if ram.contains_range(self.desc, d) && ram.contains_range(self.avail, a) && ram.contains_range(self.used, u) {
            Ok(())
        } else {
            Err(QueueError::Mem)
        }
    }

    /// Whether the driver made a chain available that was not taken yet.
    pub fn has_available(&self, ram: &GuestRam) -> Result<bool, QueueError> {
        if !self.ready || self.size == 0 {
            return Ok(false);
        }
        self.check_rings(ram)?;
        let avail_idx = ram.try_read_u16(self.avail + 2)?;
        // The driver can be at most a whole ring ahead of the device.
        if avail_idx.wrapping_sub(self.next_avail) > self.size {
            return Err(QueueError::BadChain);
        }
        Ok(avail_idx != self.next_avail)
    }

    /// Takes the next available chain. Every segment is checked to lie in RAM.
    pub fn pop(&mut self, ram: &GuestRam) -> Result<Option<DescChain>, QueueError> {
        if !self.has_available(ram)? {
            return Ok(None);
        }
        let size = self.size;
        let slot = u64::from(self.next_avail & (size - 1));
        let head = ram.try_read_u16(self.avail + 4 + 2 * slot)?;
        let mut chain = DescChain { head, readable: Vec::new(), writable: Vec::new() };
        let mut seen = [0u64; 4];
        let mut index = head;
        for _ in 0..size {
            if index >= size {
                return Err(QueueError::BadChain);
            }
            let (word, bit) = (usize::from(index >> 6) & 3, 1u64 << (index & 63));
            if seen[word] & bit != 0 {
                return Err(QueueError::BadChain);
            }
            seen[word] |= bit;
            let mut raw = [0u8; 16];
            ram.read_bytes(self.desc + 16 * u64::from(index), &mut raw)?;
            let gpa = u64::from_le_bytes([raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7]]);
            let len = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
            let flags = u16::from_le_bytes([raw[12], raw[13]]);
            let next = u16::from_le_bytes([raw[14], raw[15]]);
            if flags & DESC_F_INDIRECT != 0 {
                return Err(QueueError::Indirect);
            }
            if !ram.contains_range(gpa, len as usize) {
                return Err(QueueError::Mem);
            }
            let list = if flags & DESC_F_WRITE != 0 {
                &mut chain.writable
            } else if chain.writable.is_empty() {
                &mut chain.readable
            } else {
                return Err(QueueError::BadChain);
            };
            list.try_reserve(1).map_err(|_| QueueError::OutOfMemory)?;
            list.push(Segment { gpa, len });
            if flags & DESC_F_NEXT == 0 {
                self.next_avail = self.next_avail.wrapping_add(1);
                self.can_unpop = true;
                return Ok(Some(chain));
            }
            index = next;
        }
        Err(QueueError::BadChain)
    }

    /// Gives back the chain `pop` just took, untouched, so it waits in the
    /// guest's queue (backpressure). Only once per `pop`, and never after
    /// `push_used`; otherwise it does nothing and answers `false`.
    pub(super) fn unpop(&mut self) -> bool {
        if !self.can_unpop {
            return false;
        }
        self.can_unpop = false;
        self.next_avail = self.next_avail.wrapping_sub(1);
        true
    }

    /// The configuration generation (see the field).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns a chain to the driver with the bytes written into it. `Ok(true)`
    /// unless the driver set `VRING_AVAIL_F_NO_INTERRUPT`.
    pub fn push_used(&mut self, ram: &mut GuestRam, head: u16, written: u32) -> Result<bool, QueueError> {
        self.push_used_with(ram, head, written, false)
    }

    /// [`Self::push_used`] after [`Self::prepare_used_write`]: allocates nothing.
    pub fn push_used_prepared(&mut self, ram: &mut GuestRam, head: u16, written: u32) -> Result<bool, QueueError> {
        self.push_used_with(ram, head, written, true)
    }

    fn push_used_with(&mut self, ram: &mut GuestRam, head: u16, written: u32, prepared: bool) -> Result<bool, QueueError> {
        if self.size == 0 {
            return Err(QueueError::BadChain);
        }
        self.check_rings(ram)?;
        let entry = self.used + 4 + 8 * u64::from(self.next_used & (self.size - 1));
        let mut raw = [0u8; 8];
        raw[..4].copy_from_slice(&u32::from(head).to_le_bytes());
        raw[4..].copy_from_slice(&written.to_le_bytes());
        let next = self.next_used.wrapping_add(1);
        if prepared {
            store_prepared(ram, entry, &raw)?;
            store_prepared(ram, self.used + 2, &next.to_le_bytes())?;
        } else {
            ram.write_bytes(entry, &raw)?;
            ram.try_write_u16(self.used + 2, next)?;
        }
        self.can_unpop = false;
        self.next_used = next;
        let flags = ram.try_read_u16(self.avail)?;
        Ok(flags & VRING_AVAIL_F_NO_INTERRUPT == 0)
    }

    /// Promotes the guest pages the next `push_used` stores to (its used
    /// entry and `used.idx`), so that store allocates no page.
    pub fn prepare_used_write(&self, ram: &mut GuestRam) -> Result<(), QueueError> {
        if self.size == 0 {
            return Err(QueueError::BadChain);
        }
        self.check_rings(ram)?;
        prepare_range(ram, self.used + 4 + 8 * u64::from(self.next_used & (self.size - 1)), 8)?;
        prepare_range(ram, self.used + 2, 2)
    }

    fn state(&self) -> VirtqueueState {
        let Virtqueue { size, ready, desc, avail, used, next_avail, next_used, .. } = *self;
        VirtqueueState { size, ready, desc, avail, used, next_avail, next_used }
    }

    fn from_state(s: &VirtqueueState) -> Self {
        let VirtqueueState { size, ready, desc, avail, used, next_avail, next_used } = *s;
        Virtqueue { size, ready, desc, avail, used, next_avail, next_used, can_unpop: false, generation: 0 }
    }

    /// Back to the reset state, in a new generation.
    fn clear(&mut self) {
        *self = Virtqueue { generation: self.generation.wrapping_add(1), ..Virtqueue::default() };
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
    /// Reads the configuration space at `offset` (any width).
    fn read_config(&self, offset: u64, data: &mut [u8]);
    /// Serves the queues through `poll` (which bounds chains and budget) with
    /// the negotiated `features`. On an error, what `poll` recorded before it
    /// (completed chains, their cost and interrupt requests) still stands.
    fn process(
        &mut self,
        queues: &mut [Virtqueue],
        ram: &mut GuestRam,
        audit: &mut VmAuditRing,
        wall_ns: u64,
        features: u64,
        poll: &mut ChainPoll,
    ) -> Result<(), QueueError>;
    /// Forgets everything the driver set up.
    fn reset(&mut self);
    /// The driver stopped queue `queue` (`QUEUE_READY = 0`): whatever the
    /// device keeps in flight for it is dropped without touching guest RAM.
    fn on_queue_reset(&mut self, _queue: usize) {}
    /// Bounded host-side cleanup (e.g. what a reset left to free), charged
    /// through `poll`; runs at every service, the device live or not, before
    /// any queue is served. `true` while more remains.
    fn maintenance(&mut self, _poll: &mut ChainPoll) -> bool {
        false
    }
    /// Cleanup remains for [`Self::maintenance`].
    fn has_maintenance(&self) -> bool {
        false
    }
}

/// Copies `data[offset..]` into `out`, zero beyond the end.
pub fn config_bytes(data: &[u8], offset: u64, out: &mut [u8]) {
    for (i, byte) in out.iter_mut().enumerate() {
        let index = usize::try_from(offset).ok().and_then(|o| o.checked_add(i));
        *byte = index.and_then(|index| data.get(index)).copied().unwrap_or(0);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VirtqueueState {
    pub size: u16,
    pub ready: bool,
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
    pub next_avail: u16,
    pub next_used: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VirtioTransportState {
    pub status: u32,
    pub device_features_sel: u32,
    pub driver_features_sel: u32,
    pub driver_features: u64,
    pub queue_sel: u32,
    pub interrupt_status: u32,
    pub notify_pending: bool,
    pub shm_sel: u32,
    pub queues: Vec<VirtqueueState>,
}

impl VirtioMmio<super::VirtioFsDevice> {
    pub(crate) fn into_workspace(self) -> super::CowOverlayFs {
        self.device.fs
    }
}

/// A [`VirtioDevice`] with its MMIO registers, in slot `slot`.
pub struct VirtioMmio<D: VirtioDevice> {
    device: D,
    slot: u8,
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    queues: Vec<Virtqueue>,
    interrupt_status: u32,
    notify_pending: bool,
    shm_sel: u32,
}

impl<D: VirtioDevice> VirtioMmio<D> {
    pub fn new(device: D, slot: u8) -> Self {
        let queues = vec![Virtqueue::default(); device.queue_count()];
        Self {
            device,
            slot,
            status: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            queues,
            interrupt_status: 0,
            notify_pending: false,
            shm_sel: 0,
        }
    }

    pub fn device(&self) -> &D {
        &self.device
    }
    pub(crate) fn device_mut(&mut self) -> &mut D {
        &mut self.device
    }
    pub fn slot(&self) -> u8 {
        self.slot
    }
    pub fn status(&self) -> u32 {
        self.status
    }
    pub fn interrupt_status(&self) -> u32 {
        self.interrupt_status
    }
    pub fn queues(&self) -> &[Virtqueue] {
        &self.queues
    }
    /// The level of the device's interrupt line.
    pub fn irq_asserted(&self) -> bool {
        self.interrupt_status != 0
    }
    /// The guest notified a queue (or the last poll hit the chain cap) since the last service.
    pub fn has_pending_notify(&self) -> bool {
        self.notify_pending
    }
    /// Asks for a service at the next `sync_irqs`, e.g. after the host queued data.
    pub fn request_service(&mut self) {
        self.notify_pending = true;
    }
    /// The features the driver accepted (frozen from `FEATURES_OK` on).
    pub fn driver_features(&self) -> u64 {
        self.driver_features
    }
    /// Features accepted, the driver up, and no reset or failure latched.
    pub fn is_live(&self) -> bool {
        self.status & status::LIVE == status::LIVE && self.status & (status::NEEDS_RESET | status::FAILED) == 0
    }

    fn offered_features(&self) -> u64 {
        self.device.features() | VIRTIO_F_VERSION_1
    }

    /// The driver may only accept what was offered, and must accept `VERSION_1`.
    fn features_acceptable(&self) -> bool {
        self.driver_features & !self.offered_features() == 0 && self.driver_features & VIRTIO_F_VERSION_1 != 0
    }

    /// The selected queue while the driver is still setting it up; any
    /// change to it starts a new generation.
    fn setup_queue(&mut self) -> Option<&mut Virtqueue> {
        let q = self.queues.get_mut(self.queue_sel as usize).filter(|q| !q.ready)?;
        q.generation = q.generation.wrapping_add(1);
        Some(q)
    }

    fn reset(&mut self) {
        self.status = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        self.interrupt_status = 0;
        self.notify_pending = false;
        self.shm_sel = 0;
        self.queues.iter_mut().for_each(Virtqueue::clear);
        self.device.reset();
        // Cleanup the reset left runs in later services, the driver back or not.
        self.notify_pending = self.device.has_maintenance();
    }

    pub fn mmio_read(&mut self, offset: u64, size: usize) -> u64 {
        if offset >= reg::CONFIG {
            let mut buf = [0u8; 8];
            let size = size.min(8);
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
            // No shared memory regions: all ones means "no DAX window" (§4.2.2).
            reg::SHM_LEN_LOW | reg::SHM_LEN_HIGH | reg::SHM_BASE_LOW | reg::SHM_BASE_HIGH => u32::MAX,
            _ => 0,
        };
        u64::from(value)
    }

    /// A guest write. `true` when it can change the interrupt line or needs a
    /// service (`QUEUE_NOTIFY` of a ready queue on a live device,
    /// `INTERRUPT_ACK`, `STATUS`). `STATUS = 0` resets; otherwise the driver
    /// only adds bits, `FAILED` (or no `FEATURES_OK`) clears `DRIVER_OK`, and
    /// `NEEDS_RESET` stays set until that reset.
    pub fn mmio_write(&mut self, offset: u64, size: usize, value: u64) -> bool {
        if offset >= reg::CONFIG || size != 4 {
            return false;
        }
        let value = value as u32;
        let max = u32::from(self.device.queue_max_size());
        let low = |addr: &mut u64| *addr = (*addr & !0xffff_ffff) | u64::from(value);
        let high = |addr: &mut u64| *addr = (*addr & 0xffff_ffff) | (u64::from(value) << 32);
        match offset {
            reg::DEVICE_FEATURES_SEL => self.device_features_sel = value,
            reg::DRIVER_FEATURES_SEL => self.driver_features_sel = value,
            // Features freeze once accepted.
            reg::DRIVER_FEATURES if self.status & status::LIVE == 0 => match self.driver_features_sel {
                0 => self.driver_features = (self.driver_features & !0xffff_ffff) | u64::from(value),
                1 => self.driver_features = (self.driver_features & 0xffff_ffff) | (u64::from(value) << 32),
                _ => {}
            },
            reg::QUEUE_SEL => self.queue_sel = value,
            reg::QUEUE_NUM => {
                if let Some(queue) = self.setup_queue() {
                    let valid = value != 0 && value.is_power_of_two() && value <= max;
                    queue.size = if valid { value as u16 } else { 0 };
                }
            }
            reg::QUEUE_READY => {
                let qi = self.queue_sel as usize;
                if let Some(queue) = self.queues.get_mut(qi) {
                    let was_ready = queue.ready;
                    queue.ready = value == 1 && queue.size != 0;
                    if !queue.ready {
                        // A stopped queue starts over from index 0 (§4.2.2),
                        // and nothing popped before is ever returned to it.
                        (queue.next_avail, queue.next_used, queue.can_unpop) = (0, 0, false);
                        queue.generation = queue.generation.wrapping_add(1);
                        if was_ready {
                            self.device.on_queue_reset(qi);
                        }
                    }
                }
            }
            reg::QUEUE_DESC_LOW => self.setup_queue().map_or((), |q| low(&mut q.desc)),
            reg::QUEUE_DESC_HIGH => self.setup_queue().map_or((), |q| high(&mut q.desc)),
            reg::QUEUE_DRIVER_LOW => self.setup_queue().map_or((), |q| low(&mut q.avail)),
            reg::QUEUE_DRIVER_HIGH => self.setup_queue().map_or((), |q| high(&mut q.avail)),
            reg::QUEUE_DEVICE_LOW => self.setup_queue().map_or((), |q| low(&mut q.used)),
            reg::QUEUE_DEVICE_HIGH => self.setup_queue().map_or((), |q| high(&mut q.used)),
            reg::SHM_SEL => self.shm_sel = value,
            reg::QUEUE_NOTIFY => {
                // The value names the queue (no NOTIFICATION_DATA): only a ready one counts.
                let ready = self.queues.get(value as usize).is_some_and(|q| q.ready);
                if !ready || !self.is_live() {
                    return false;
                }
                self.notify_pending = true;
                return true;
            }
            reg::INTERRUPT_ACK => {
                self.interrupt_status &= !value;
                return true;
            }
            reg::STATUS => {
                if value == 0 {
                    self.reset();
                    return true;
                }
                // The driver never clears a bit (§2.1.2); reserved bits are dropped.
                let mut next = (value | self.status) & status::DRIVER_SET;
                if next & !self.status & status::FEATURES_OK != 0 && !self.features_acceptable() {
                    next &= !status::FEATURES_OK;
                }
                // DRIVER_OK needs accepted features and no FAILED.
                if next & status::FEATURES_OK == 0 || next & status::FAILED != 0 {
                    next &= !status::DRIVER_OK;
                }
                if next & status::DRIVER_OK != 0 && self.status & status::DRIVER_OK == 0 {
                    self.notify_pending = true;
                }
                // Only a reset clears NEEDS_RESET.
                self.status = next | (self.status & status::NEEDS_RESET);
                return true;
            }
            _ => {}
        }
        false
    }

    /// Runs the device's maintenance (live or not), then serves the queues if
    /// the device is live and no maintenance remains, within `chains` (left
    /// for the whole bus) and `budget`, and charges both; returns the budget
    /// units spent, never more than `budget`; the notify stays pending while
    /// maintenance remains. Chains completed before a fault keep
    /// their cost and `INT_USED`; the fault itself costs `chain_cost(0)` (or
    /// what is left of the budget), sets `NEEDS_RESET`, raises `INT_CONFIG`
    /// and is audited, and nothing is served again until a reset. A queue
    /// the allowance or budget cut short stays pending. With no chain left
    /// for the bus or less than `chain_cost(0)` of budget, nothing is popped,
    /// probed or charged and the notify stays pending.
    pub fn service_bounded(&mut self, ram: &mut GuestRam, audit: &mut VmAuditRing, wall_ns: u64, chains: &mut usize, budget: &mut u64) -> u64 {
        let live = self.is_live();
        if !live && !self.device.has_maintenance() {
            self.notify_pending = false;
            return 0;
        }
        if *chains == 0 || *budget < chain_cost(0) {
            return 0;
        }
        self.notify_pending = false;
        let mut poll = ChainPoll::new(*chains, *budget);
        let result = if self.device.maintenance(&mut poll) || !live {
            Ok(())
        } else {
            self.device.process(&mut self.queues, ram, audit, wall_ns, self.driver_features, &mut poll)
        };
        *chains = chains.saturating_sub(poll.chains());
        let mut cost = poll.out.cost;
        if poll.out.raise_irq {
            self.interrupt_status |= INT_USED;
        }
        match result {
            Ok(()) => self.notify_pending = poll.out.more_work || self.device.has_maintenance(),
            Err(err) => {
                self.status |= status::NEEDS_RESET;
                self.interrupt_status |= INT_CONFIG;
                audit.push(AuditEvent::VirtioNeedsReset { slot: self.slot, reason: err.audit_reason() });
                cost = cost.saturating_add(chain_cost(0).min(budget.saturating_sub(cost)));
            }
        }
        debug_assert!(cost <= *budget, "virtio service spent {cost} of a budget of {}", *budget);
        *budget = budget.saturating_sub(cost);
        cost
    }

    pub fn snapshot_transport(&self) -> Result<VirtioTransportState, SoftVmError> {
        let mut queues = Vec::new();
        queues.try_reserve_exact(self.queues.len()).map_err(|_| SoftVmError::OutOfMemory)?;
        queues.extend(self.queues.iter().map(Virtqueue::state));
        Ok(VirtioTransportState {
            status: self.status,
            device_features_sel: self.device_features_sel,
            driver_features_sel: self.driver_features_sel,
            driver_features: self.driver_features,
            queue_sel: self.queue_sel,
            interrupt_status: self.interrupt_status,
            notify_pending: self.notify_pending,
            shm_sel: self.shm_sel,
            queues,
        })
    }

    /// Restores registers and queues after checking every field against the
    /// device and the restored `ram`: only driver-settable status bits (plus
    /// `NEEDS_RESET`), `DRIVER_OK` only with `FEATURES_OK` and without
    /// `FAILED`, accepted features offered and including `VERSION_1`, the
    /// queue count, power-of-two sizes within the maximum, the rings of each
    /// ready queue aligned and in RAM, on a live device each ready queue's
    /// available index at most a ring ahead of the device, and with
    /// `DRIVER_OK` (and no `NEEDS_RESET`) each ready queue's `used.idx` in RAM
    /// equal to the device's next used index and no chain in flight (the
    /// next available index equal to the next used one: a checkpoint is
    /// only taken with every popped chain returned), and both indices 0 on
    /// every queue that is not ready.
    pub fn restore_transport(&mut self, state: &VirtioTransportState, ram: &GuestRam) -> Result<(), SoftVmError> {
        self.check_transport(state, ram)?;
        self.install_transport(state);
        Ok(())
    }

    /// The checks of [`Self::restore_transport`], changing nothing.
    pub(crate) fn check_transport(&self, state: &VirtioTransportState, ram: &GuestRam) -> Result<(), SoftVmError> {
        let bad = SoftVmError::InvalidSnapshot;
        if state.queues.len() != self.device.queue_count() {
            return Err(bad("virtio queue count"));
        }
        let st = state.status;
        let regs_ok = st & !(status::DRIVER_SET | status::NEEDS_RESET) == 0
            && (st & status::DRIVER_OK == 0 || (st & status::FEATURES_OK != 0 && st & status::FAILED == 0))
            && (st & status::FEATURES_OK == 0 || state.driver_features & VIRTIO_F_VERSION_1 != 0)
            && state.interrupt_status & !(INT_USED | INT_CONFIG) == 0
            && state.driver_features & !self.offered_features() == 0;
        if !regs_ok {
            return Err(bad("virtio transport registers"));
        }
        let live = st & status::LIVE == status::LIVE && st & (status::NEEDS_RESET | status::FAILED) == 0;
        let max = self.device.queue_max_size();
        for s in &state.queues {
            if s.size != 0 && (!s.size.is_power_of_two() || s.size > max) {
                return Err(bad("virtio queue size"));
            }
            let q = Virtqueue::from_state(s);
            if q.ready && (q.size == 0 || q.check_rings(ram).is_err()) {
                return Err(bad("virtio queue rings"));
            }
            if q.ready && live && q.has_available(ram).is_err() {
                return Err(bad("virtio queue index"));
            }
            let driver_ok = st & status::DRIVER_OK != 0 && st & status::NEEDS_RESET == 0;
            if q.ready && driver_ok && ram.try_read_u16(q.used + 2).ok() != Some(q.next_used) {
                return Err(bad("virtio used index"));
            }
            if q.ready && driver_ok && q.next_avail != q.next_used {
                return Err(bad("virtio chain in flight"));
            }
            // Stopping a queue zeroes both indices; it restarts from 0.
            if !q.ready && (q.next_avail != 0 || q.next_used != 0) {
                return Err(bad("virtio stopped queue progress"));
            }
        }
        Ok(())
    }

    /// Installs a checked transport state; every queue starts a new generation.
    pub(super) fn install_transport(&mut self, state: &VirtioTransportState) {
        self.status = state.status;
        self.device_features_sel = state.device_features_sel;
        self.driver_features_sel = state.driver_features_sel;
        self.driver_features = state.driver_features;
        self.queue_sel = state.queue_sel;
        self.interrupt_status = state.interrupt_status;
        self.notify_pending = state.notify_pending || self.device.has_maintenance();
        self.shm_sel = state.shm_sel;
        for (q, s) in self.queues.iter_mut().zip(&state.queues) {
            *q = Virtqueue { generation: q.generation.wrapping_add(1), ..Virtqueue::from_state(s) };
        }
    }
}
