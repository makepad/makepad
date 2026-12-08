//! VirtIO 1.2 over MMIO (transport version 2) with split virtqueues.
//!
//! Both halves live here so one host test drives a driver against a device: the kernel uses the
//! driver half (`MmioBus`, `driver_*`, `DriverQueue`), the KVM monitor the device half
//! (`MmioDevice`, `DeviceQueue`, `GuestMem`, `blk_serve`).

use crate::hal::HalError;
use core::sync::atomic::{fence, Ordering};

pub const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // "virt"
pub const VIRTIO_MMIO_VERSION: u32 = 2;
pub const VIRTIO_VENDOR_MAKEPAD: u32 = 0x4450_4B4D; // "MKPD"
/// Entries per queue. One queue (descriptors, driver ring, device ring) fits one 4 KiB page.
pub const QUEUE_SIZE: usize = 64;
pub const MAX_QUEUES: usize = 2;

/// Register offsets of the MMIO transport.
pub mod reg {
    pub const MAGIC: u64 = 0x000;
    pub const VERSION: u64 = 0x004;
    pub const DEVICE_ID: u64 = 0x008;
    pub const VENDOR_ID: u64 = 0x00C;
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
    pub const QUEUE_DEVICE_LOW: u64 = 0x0A0;
    pub const QUEUE_DEVICE_HIGH: u64 = 0x0A4;
    pub const CONFIG_GENERATION: u64 = 0x0FC;
    pub const CONFIG: u64 = 0x100;
}

pub const STATUS_ACKNOWLEDGE: u32 = 1;
pub const STATUS_DRIVER: u32 = 2;
pub const STATUS_DRIVER_OK: u32 = 4;
pub const STATUS_FEATURES_OK: u32 = 8;
pub const STATUS_FAILED: u32 = 128;

pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
pub const VIRTIO_NET_F_MAC: u64 = 1 << 5;
pub const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;

pub const VIRTQ_DESC_F_NEXT: u16 = 1;
pub const VIRTQ_DESC_F_WRITE: u16 = 2; // the device writes this buffer
pub const INT_USED_RING: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VirtqDesc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}
const _: () = assert!(core::mem::size_of::<VirtqDesc>() == 16);

#[repr(C)]
pub struct VirtqAvail<const N: usize> {
    pub flags: u16,
    pub idx: u16,
    pub ring: [u16; N],
    pub used_event: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VirtqUsedElem {
    pub id: u32,
    pub len: u32,
}

#[repr(C)]
pub struct VirtqUsed<const N: usize> {
    pub flags: u16,
    pub idx: u16,
    pub ring: [VirtqUsedElem; N],
    pub avail_event: u16,
}

/// Where the three parts of a queue sit in its page.
pub const QUEUE_DESC_OFFSET: usize = 0;
pub const QUEUE_AVAIL_OFFSET: usize = 1024;
pub const QUEUE_USED_OFFSET: usize = 2048;
pub const QUEUE_MEM_LEN: usize = 4096;
const _: () = assert!(core::mem::size_of::<VirtqDesc>() * QUEUE_SIZE <= QUEUE_AVAIL_OFFSET);
const _: () = assert!(QUEUE_AVAIL_OFFSET + core::mem::size_of::<VirtqAvail<QUEUE_SIZE>>() <= QUEUE_USED_OFFSET);
const _: () = assert!(QUEUE_USED_OFFSET + core::mem::size_of::<VirtqUsed<QUEUE_SIZE>>() <= QUEUE_MEM_LEN);
const _: () = assert!(QUEUE_SIZE.is_power_of_two());

// Field offsets inside the driver and device rings.
const RING_IDX: usize = 2;
const RING_ENTRIES: usize = 4;

// ---------------------------------------------------------------------------------------------
// virtio-blk and virtio-net wire formats
// ---------------------------------------------------------------------------------------------

pub const SECTOR_SIZE: usize = 512;
pub const VIRTIO_BLK_T_IN: u32 = 0;
pub const VIRTIO_BLK_T_OUT: u32 = 1;
pub const VIRTIO_BLK_T_FLUSH: u32 = 4;
pub const VIRTIO_BLK_S_OK: u8 = 0;
pub const VIRTIO_BLK_S_IOERR: u8 = 1;
pub const VIRTIO_BLK_S_UNSUPP: u8 = 2;
pub const BLK_REQ_HDR_LEN: usize = 16;
/// `virtio_net_hdr_v1`: all zero for a plain frame in either direction.
pub const NET_HDR_LEN: usize = 12;
pub const NET_QUEUE_RX: u32 = 0;
pub const NET_QUEUE_TX: u32 = 1;

/// virtio-input: the device fills buffers of the event queue, one event each.
pub const INPUT_QUEUE_EVENT: u32 = 0;
/// virtio-input: the driver's status reports (LEDs); the device takes and drops them.
pub const INPUT_QUEUE_STATUS: u32 = 1;
pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;
/// `struct virtio_input_event` on the wire, little-endian.
pub const INPUT_EVENT_LEN: usize = 8;

/// One input event, as Linux's evdev names them: a key or button (`EV_KEY`, value 1 down,
/// 0 up, 2 repeat), a relative or absolute axis, or `EV_SYN`, which ends a group of events
/// that happened together.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VirtioInputEvent {
    pub event_type: u16,
    pub code: u16,
    pub value: i32,
}

impl VirtioInputEvent {
    pub const fn new(event_type: u16, code: u16, value: i32) -> Self {
        Self { event_type, code, value }
    }

    pub fn to_le_bytes(self) -> [u8; INPUT_EVENT_LEN] {
        let mut b = [0u8; INPUT_EVENT_LEN];
        b[0..2].copy_from_slice(&self.event_type.to_le_bytes());
        b[2..4].copy_from_slice(&self.code.to_le_bytes());
        b[4..8].copy_from_slice(&self.value.to_le_bytes());
        b
    }

    pub fn from_le_bytes(b: [u8; INPUT_EVENT_LEN]) -> Self {
        Self { event_type: u16::from_le_bytes([b[0], b[1]]), code: u16::from_le_bytes([b[2], b[3]]), value: i32::from_le_bytes([b[4], b[5], b[6], b[7]]) }
    }
}

/// `struct virtio_blk_req`'s head: type, reserved, sector.
pub fn blk_req_header(kind: u32, sector: u64) -> [u8; BLK_REQ_HDR_LEN] {
    let mut h = [0u8; BLK_REQ_HDR_LEN];
    h[0..4].copy_from_slice(&kind.to_le_bytes());
    h[8..16].copy_from_slice(&sector.to_le_bytes());
    h
}

// ---------------------------------------------------------------------------------------------
// Driver half
// ---------------------------------------------------------------------------------------------

/// One device's register block as the driver reaches it.
pub trait MmioBus {
    fn read32(&self, offset: u64) -> u32;
    fn write32(&self, offset: u64, value: u32);
    /// One byte of the device-specific configuration space (`offset` from `reg::CONFIG`).
    fn read_config8(&self, offset: u64) -> u8;
}

/// Is this register block a version 2 device of the given kind?
pub fn driver_probe<B: MmioBus>(bus: &B, device_id: u32) -> bool {
    bus.read32(reg::MAGIC) == VIRTIO_MMIO_MAGIC && bus.read32(reg::VERSION) == VIRTIO_MMIO_VERSION && bus.read32(reg::DEVICE_ID) == device_id
}

/// Resets the device and negotiates features: everything in `wanted` the device offers, plus
/// `VIRTIO_F_VERSION_1`, which is required. Returns the accepted set.
pub fn driver_negotiate<B: MmioBus>(bus: &B, device_id: u32, wanted: u64) -> Result<u64, HalError> {
    if !driver_probe(bus, device_id) {
        return Err(HalError::NotFound);
    }
    bus.write32(reg::STATUS, 0);
    bus.write32(reg::STATUS, STATUS_ACKNOWLEDGE);
    bus.write32(reg::STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
    bus.write32(reg::DEVICE_FEATURES_SEL, 0);
    let low = u64::from(bus.read32(reg::DEVICE_FEATURES));
    bus.write32(reg::DEVICE_FEATURES_SEL, 1);
    let offered = low | u64::from(bus.read32(reg::DEVICE_FEATURES)) << 32;
    if offered & VIRTIO_F_VERSION_1 == 0 {
        bus.write32(reg::STATUS, STATUS_FAILED);
        return Err(HalError::Unsupported);
    }
    let accepted = offered & (wanted | VIRTIO_F_VERSION_1);
    bus.write32(reg::DRIVER_FEATURES_SEL, 0);
    bus.write32(reg::DRIVER_FEATURES, accepted as u32);
    bus.write32(reg::DRIVER_FEATURES_SEL, 1);
    bus.write32(reg::DRIVER_FEATURES, (accepted >> 32) as u32);
    let status = STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK;
    bus.write32(reg::STATUS, status);
    if bus.read32(reg::STATUS) & STATUS_FEATURES_OK == 0 {
        bus.write32(reg::STATUS, STATUS_FAILED);
        return Err(HalError::Unsupported);
    }
    Ok(accepted)
}

/// Gives queue `index` its page (`queue_phys`, laid out by `QUEUE_*_OFFSET`) and enables it.
pub fn driver_set_queue<B: MmioBus>(bus: &B, index: u32, queue_phys: u64) -> Result<(), HalError> {
    bus.write32(reg::QUEUE_SEL, index);
    if bus.read32(reg::QUEUE_READY) != 0 {
        return Err(HalError::AlreadyMapped);
    }
    if (bus.read32(reg::QUEUE_NUM_MAX) as usize) < QUEUE_SIZE {
        return Err(HalError::Unsupported);
    }
    bus.write32(reg::QUEUE_NUM, QUEUE_SIZE as u32);
    let put = |low: u64, pa: u64| {
        bus.write32(low, pa as u32);
        bus.write32(low + 4, (pa >> 32) as u32);
    };
    put(reg::QUEUE_DESC_LOW, queue_phys + QUEUE_DESC_OFFSET as u64);
    put(reg::QUEUE_DRIVER_LOW, queue_phys + QUEUE_AVAIL_OFFSET as u64);
    put(reg::QUEUE_DEVICE_LOW, queue_phys + QUEUE_USED_OFFSET as u64);
    bus.write32(reg::QUEUE_READY, 1);
    Ok(())
}

pub fn driver_start<B: MmioBus>(bus: &B) {
    bus.write32(reg::STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK);
}

/// Stops the device: it forgets its queues and touches no guest memory afterwards.
pub fn driver_reset<B: MmioBus>(bus: &B) {
    bus.write32(reg::STATUS, 0);
}

/// Reads and acknowledges the interrupt causes. Returns them.
pub fn driver_ack_interrupt<B: MmioBus>(bus: &B) -> u32 {
    let status = bus.read32(reg::INTERRUPT_STATUS);
    if status != 0 {
        bus.write32(reg::INTERRUPT_ACK, status);
    }
    status
}

/// One buffer of a request, by physical address.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DescBuf {
    pub addr: u64,
    pub len: u32,
    pub device_writes: bool,
}

/// The driver's half of a split virtqueue over one page of DMA memory.
///
/// Cost: `add_chain` and `pop_used` are O(buffers in the chain), no search. A descriptor is
/// either on the free list or in a chain the device holds, so none can leak.
pub struct DriverQueue {
    base: *mut u8,
    free_head: u16,
    num_free: u16,
    avail_idx: u16,
    last_used: u16,
}

// The page is owned by the queue; whoever holds the queue holds the page.
unsafe impl Send for DriverQueue {}

impl DriverQueue {
    pub const fn unbound() -> Self {
        Self { base: core::ptr::null_mut(), free_head: 0, num_free: 0, avail_idx: 0, last_used: 0 }
    }

    /// Takes `page` as queue memory: clears it and chains every descriptor on the free list.
    ///
    /// # Safety
    /// `page` is `QUEUE_MEM_LEN` writable bytes, 8-byte aligned, used by nothing else while this
    /// queue (and the device it is given to) lives.
    pub unsafe fn bind(page: *mut u8) -> Self {
        core::ptr::write_bytes(page, 0, QUEUE_MEM_LEN);
        let q = Self { base: page, free_head: 0, num_free: QUEUE_SIZE as u16, avail_idx: 0, last_used: 0 };
        for i in 0..QUEUE_SIZE as u16 {
            q.desc(i).write_volatile(VirtqDesc { addr: 0, len: 0, flags: 0, next: (i + 1) % QUEUE_SIZE as u16 });
        }
        q
    }

    pub fn is_bound(&self) -> bool {
        !self.base.is_null()
    }

    pub fn num_free(&self) -> usize {
        usize::from(self.num_free)
    }

    /// The buffer address in descriptor `index`: what a request's head, as `pop_used` returns
    /// it, was given (a descriptor keeps its address while it waits on the free list).
    pub fn desc_addr(&self, index: u16) -> u64 {
        if self.base.is_null() {
            return 0;
        }
        unsafe { self.desc(index).read_volatile().addr }
    }

    fn desc(&self, i: u16) -> *mut VirtqDesc {
        unsafe { self.base.add(QUEUE_DESC_OFFSET).cast::<VirtqDesc>().add(usize::from(i) % QUEUE_SIZE) }
    }

    fn ring16(&self, part: usize, offset: usize) -> *mut u16 {
        unsafe { self.base.add(part + offset).cast::<u16>() }
    }

    /// Hands a request to the device: one descriptor per buffer, readable ones first as the
    /// device expects. `None` when the queue has too few free descriptors (or is unbound); the
    /// caller reclaims with `pop_used` and tries again. The device still has to be notified.
    pub fn add_chain(&mut self, bufs: &[DescBuf]) -> Option<u16> {
        if self.base.is_null() || bufs.is_empty() || bufs.len() > usize::from(self.num_free) {
            return None;
        }
        let head = self.free_head;
        let mut cur = head;
        for (i, buf) in bufs.iter().enumerate() {
            let last = i + 1 == bufs.len();
            unsafe {
                let d = self.desc(cur);
                let next = d.read_volatile().next;
                let flags = if buf.device_writes { VIRTQ_DESC_F_WRITE } else { 0 } | if last { 0 } else { VIRTQ_DESC_F_NEXT };
                d.write_volatile(VirtqDesc { addr: buf.addr, len: buf.len, flags, next });
                cur = next;
            }
        }
        self.free_head = cur;
        self.num_free -= bufs.len() as u16;
        unsafe {
            let slot = usize::from(self.avail_idx) % QUEUE_SIZE;
            self.ring16(QUEUE_AVAIL_OFFSET, RING_ENTRIES + slot * 2).write_volatile(head);
            self.avail_idx = self.avail_idx.wrapping_add(1);
            // The device may read the ring the moment the index moves.
            fence(Ordering::SeqCst);
            self.ring16(QUEUE_AVAIL_OFFSET, RING_IDX).write_volatile(self.avail_idx);
            fence(Ordering::SeqCst);
        }
        Some(head)
    }

    /// The next request the device finished: its head descriptor and the bytes the device wrote.
    /// Its descriptors go back on the free list.
    pub fn pop_used(&mut self) -> Option<(u16, u32)> {
        if self.base.is_null() {
            return None;
        }
        fence(Ordering::SeqCst);
        let used_idx = unsafe { self.ring16(QUEUE_USED_OFFSET, RING_IDX).read_volatile() };
        if used_idx == self.last_used {
            return None;
        }
        let slot = usize::from(self.last_used) % QUEUE_SIZE;
        let elem = unsafe { self.base.add(QUEUE_USED_OFFSET + RING_ENTRIES + slot * 8).cast::<VirtqUsedElem>().read_volatile() };
        self.last_used = self.last_used.wrapping_add(1);
        let head = (elem.id as usize % QUEUE_SIZE) as u16;
        // Walk to the chain's tail and splice the whole chain in front of the free list.
        let (mut tail, mut count) = (head, 1u16);
        unsafe {
            while self.desc(tail).read_volatile().flags & VIRTQ_DESC_F_NEXT != 0 && usize::from(count) < QUEUE_SIZE {
                tail = self.desc(tail).read_volatile().next;
                count += 1;
            }
            let mut d = self.desc(tail).read_volatile();
            (d.flags, d.next) = (0, self.free_head);
            self.desc(tail).write_volatile(d);
        }
        self.free_head = head;
        self.num_free += count;
        Some((head, elem.len))
    }
}

// ---------------------------------------------------------------------------------------------
// Device half
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VirtioError {
    /// A queue or buffer address outside guest memory.
    BadGuestAddress,
    /// A descriptor chain that loops, is too long or names a descriptor outside the table.
    BadChain,
}

/// Guest-physical memory as the device model sees it.
pub trait GuestMem {
    /// The host address of `len` guest bytes at `gpa`, or `None` if any of them is not RAM.
    fn ptr(&self, gpa: u64, len: usize) -> Option<*mut u8>;

    fn read(&self, gpa: u64, out: &mut [u8]) -> Result<(), VirtioError> {
        let p = self.ptr(gpa, out.len()).ok_or(VirtioError::BadGuestAddress)?;
        unsafe { core::ptr::copy_nonoverlapping(p, out.as_mut_ptr(), out.len()) };
        Ok(())
    }

    fn write(&self, gpa: u64, data: &[u8]) -> Result<(), VirtioError> {
        let p = self.ptr(gpa, data.len()).ok_or(VirtioError::BadGuestAddress)?;
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len()) };
        Ok(())
    }

    fn read_u16(&self, gpa: u64) -> Result<u16, VirtioError> {
        let mut b = [0u8; 2];
        self.read(gpa, &mut b)?;
        Ok(u16::from_le_bytes(b))
    }
}

/// One request as the device took it off the driver ring.
#[derive(Clone, Copy)]
pub struct Chain {
    pub head: u16,
    pub len: usize,
    pub bufs: [DescBuf; QUEUE_SIZE],
}

impl Chain {
    pub fn bufs(&self) -> &[DescBuf] {
        &self.bufs[..self.len]
    }
}

/// The device's half of one split virtqueue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceQueue {
    pub num: u16,
    pub ready: bool,
    pub desc_gpa: u64,
    pub avail_gpa: u64,
    pub used_gpa: u64,
    last_avail: u16,
    used_idx: u16,
}

impl DeviceQueue {
    pub const fn new() -> Self {
        Self { num: 0, ready: false, desc_gpa: 0, avail_gpa: 0, used_gpa: 0, last_avail: 0, used_idx: 0 }
    }

    /// The next request the driver made available, if any.
    pub fn pop_avail<M: GuestMem>(&mut self, mem: &M) -> Result<Option<Chain>, VirtioError> {
        if !self.ready || self.num == 0 {
            return Ok(None);
        }
        fence(Ordering::SeqCst);
        if mem.read_u16(self.avail_gpa + RING_IDX as u64)? == self.last_avail {
            return Ok(None);
        }
        let slot = u64::from(self.last_avail % self.num);
        let head = mem.read_u16(self.avail_gpa + RING_ENTRIES as u64 + slot * 2)?;
        let mut chain = Chain { head, len: 0, bufs: [DescBuf::default(); QUEUE_SIZE] };
        let mut cur = head;
        loop {
            if cur >= self.num || chain.len == usize::from(self.num).min(QUEUE_SIZE) {
                return Err(VirtioError::BadChain);
            }
            let mut raw = [0u8; 16];
            mem.read(self.desc_gpa + u64::from(cur) * 16, &mut raw)?;
            let flags = u16::from_le_bytes([raw[12], raw[13]]);
            chain.bufs[chain.len] = DescBuf {
                addr: u64::from_le_bytes([raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7]]),
                len: u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]),
                device_writes: flags & VIRTQ_DESC_F_WRITE != 0,
            };
            chain.len += 1;
            if flags & VIRTQ_DESC_F_NEXT == 0 {
                break;
            }
            cur = u16::from_le_bytes([raw[14], raw[15]]);
        }
        self.last_avail = self.last_avail.wrapping_add(1);
        Ok(Some(chain))
    }

    /// Returns a request to the driver with the number of bytes written into it.
    pub fn push_used<M: GuestMem>(&mut self, mem: &M, head: u16, written: u32) -> Result<(), VirtioError> {
        let slot = u64::from(self.used_idx % self.num.max(1));
        let mut elem = [0u8; 8];
        elem[0..4].copy_from_slice(&u32::from(head).to_le_bytes());
        elem[4..8].copy_from_slice(&written.to_le_bytes());
        mem.write(self.used_gpa + RING_ENTRIES as u64 + slot * 8, &elem)?;
        self.used_idx = self.used_idx.wrapping_add(1);
        fence(Ordering::SeqCst);
        mem.write(self.used_gpa + RING_IDX as u64, &self.used_idx.to_le_bytes())?;
        fence(Ordering::SeqCst);
        Ok(())
    }
}

/// What a register write asks the device model to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmioEffect {
    None,
    /// The driver put requests on this queue.
    Notify(u32),
    /// The driver reset the device: drop every request in flight.
    Reset,
}

/// The device's half of the MMIO transport: the register block of one device.
#[derive(Clone, Copy, Debug)]
pub struct MmioDevice {
    pub device_id: u32,
    pub device_features: u64,
    pub driver_features: u64,
    pub status: u32,
    pub interrupt_status: u32,
    pub queues: [DeviceQueue; MAX_QUEUES],
    queue_count: u32,
    config: [u8; 32],
    config_len: usize,
    device_features_sel: u32,
    driver_features_sel: u32,
    queue_sel: u32,
}

impl MmioDevice {
    /// `config` is the device-specific configuration space (at most 32 bytes are kept).
    pub fn new(device_id: u32, features: u64, config: &[u8], queue_count: usize) -> Self {
        let mut space = [0u8; 32];
        let config_len = config.len().min(space.len());
        space[..config_len].copy_from_slice(&config[..config_len]);
        Self {
            device_id,
            device_features: features | VIRTIO_F_VERSION_1,
            driver_features: 0,
            status: 0,
            interrupt_status: 0,
            queues: [DeviceQueue::new(); MAX_QUEUES],
            queue_count: queue_count.min(MAX_QUEUES) as u32,
            config: space,
            config_len,
            device_features_sel: 0,
            driver_features_sel: 0,
            queue_sel: 0,
        }
    }

    /// The driver finished its setup and the device may use its queues.
    pub fn is_live(&self) -> bool {
        self.status & STATUS_DRIVER_OK != 0 && self.status & STATUS_FAILED == 0
    }

    fn queue(&self) -> Option<&DeviceQueue> {
        (self.queue_sel < self.queue_count).then(|| &self.queues[self.queue_sel as usize])
    }

    /// A register read of `len` bytes. Registers are 32 bits wide; the configuration space
    /// reads at any width.
    pub fn read(&self, offset: u64, len: usize) -> u64 {
        if offset >= reg::CONFIG {
            let at = (offset - reg::CONFIG) as usize;
            let mut v = 0u64;
            for i in 0..len.min(8) {
                let byte = if at + i < self.config_len { self.config[at + i] } else { 0 };
                v |= u64::from(byte) << (8 * i);
            }
            return v;
        }
        let v = match offset {
            reg::MAGIC => VIRTIO_MMIO_MAGIC,
            reg::VERSION => VIRTIO_MMIO_VERSION,
            reg::DEVICE_ID => self.device_id,
            reg::VENDOR_ID => VIRTIO_VENDOR_MAKEPAD,
            reg::DEVICE_FEATURES => match self.device_features_sel {
                0 => self.device_features as u32,
                1 => (self.device_features >> 32) as u32,
                _ => 0,
            },
            reg::QUEUE_NUM_MAX => self.queue().map_or(0, |_| QUEUE_SIZE as u32),
            reg::QUEUE_READY => self.queue().map_or(0, |q| u32::from(q.ready)),
            reg::INTERRUPT_STATUS => self.interrupt_status,
            reg::STATUS => self.status,
            _ => 0,
        };
        u64::from(v)
    }

    /// A register write. Anything but a 32-bit write below the configuration space is ignored.
    pub fn write(&mut self, offset: u64, len: usize, value: u64) -> MmioEffect {
        if offset >= reg::CONFIG || len != 4 {
            return MmioEffect::None;
        }
        let v = value as u32;
        let sel = self.queue_sel as usize;
        let queue_open = self.queue_sel < self.queue_count && !self.queues[sel].ready;
        let set_low = |old: u64| (old & !0xFFFF_FFFF) | u64::from(v);
        let set_high = |old: u64| (old & 0xFFFF_FFFF) | u64::from(v) << 32;
        match offset {
            reg::DEVICE_FEATURES_SEL => self.device_features_sel = v,
            reg::DRIVER_FEATURES_SEL => self.driver_features_sel = v,
            reg::DRIVER_FEATURES => match self.driver_features_sel {
                0 => self.driver_features = set_low(self.driver_features),
                1 => self.driver_features = set_high(self.driver_features),
                _ => {}
            },
            reg::QUEUE_SEL => self.queue_sel = v,
            reg::QUEUE_NUM if queue_open => self.queues[sel].num = v as u16,
            reg::QUEUE_DESC_LOW if queue_open => self.queues[sel].desc_gpa = set_low(self.queues[sel].desc_gpa),
            reg::QUEUE_DESC_HIGH if queue_open => self.queues[sel].desc_gpa = set_high(self.queues[sel].desc_gpa),
            reg::QUEUE_DRIVER_LOW if queue_open => self.queues[sel].avail_gpa = set_low(self.queues[sel].avail_gpa),
            reg::QUEUE_DRIVER_HIGH if queue_open => self.queues[sel].avail_gpa = set_high(self.queues[sel].avail_gpa),
            reg::QUEUE_DEVICE_LOW if queue_open => self.queues[sel].used_gpa = set_low(self.queues[sel].used_gpa),
            reg::QUEUE_DEVICE_HIGH if queue_open => self.queues[sel].used_gpa = set_high(self.queues[sel].used_gpa),
            reg::QUEUE_READY if queue_open && v == 1 => {
                let q = &mut self.queues[sel];
                // Only a power-of-two size up to ours is a queue this device can index.
                q.ready = q.num != 0 && q.num.is_power_of_two() && usize::from(q.num) <= QUEUE_SIZE;
            }
            reg::QUEUE_NOTIFY if self.is_live() && v < self.queue_count => return MmioEffect::Notify(v),
            reg::INTERRUPT_ACK => self.interrupt_status &= !v,
            reg::STATUS if v == 0 => {
                *self = Self { status: 0, ..Self::new(self.device_id, self.device_features, &self.config[..self.config_len], self.queue_count as usize) };
                return MmioEffect::Reset;
            }
            reg::STATUS => {
                self.status = v;
                // A driver that asks for what was not offered, or not for version 1, is refused.
                let bad = self.driver_features & !self.device_features != 0 || self.driver_features & VIRTIO_F_VERSION_1 == 0;
                if v & STATUS_FEATURES_OK != 0 && bad {
                    self.status &= !STATUS_FEATURES_OK;
                }
            }
            _ => {}
        }
        MmioEffect::None
    }

    /// Marks "a request came back" for the driver; the caller then raises the interrupt line.
    pub fn raise_used(&mut self) {
        self.interrupt_status |= INT_USED_RING;
    }
}

/// Device side of virtio-input: puts `event` into the next buffer the driver made available on
/// the event queue and marks it used. `Ok(false)`: the device is not live or the driver has no
/// buffer out, and the event is the caller's to keep for later. On `Ok(true)` the caller
/// raises the interrupt line.
///
/// Cost: one descriptor chain and 8 bytes.
pub fn input_deliver<M: GuestMem>(dev: &mut MmioDevice, mem: &M, event: VirtioInputEvent) -> Result<bool, VirtioError> {
    if !dev.is_live() {
        return Ok(false);
    }
    let queue = &mut dev.queues[INPUT_QUEUE_EVENT as usize];
    let Some(chain) = queue.pop_avail(mem)? else { return Ok(false) };
    let buf = chain.bufs().first().filter(|b| b.device_writes && b.len as usize >= INPUT_EVENT_LEN).ok_or(VirtioError::BadChain)?;
    mem.write(buf.addr, &event.to_le_bytes())?;
    queue.push_used(mem, chain.head, INPUT_EVENT_LEN as u32)?;
    dev.raise_used();
    Ok(true)
}

/// Device side of virtio-input's status queue: takes every report the driver sent and hands
/// the buffers back unread. Returns how many came back (the caller raises the interrupt line
/// when that is not 0).
pub fn input_drain_status<M: GuestMem>(dev: &mut MmioDevice, mem: &M) -> Result<usize, VirtioError> {
    let queue = &mut dev.queues[INPUT_QUEUE_STATUS as usize];
    let mut taken = 0;
    while let Some(chain) = queue.pop_avail(mem)? {
        queue.push_used(mem, chain.head, 0)?;
        taken += 1;
    }
    if taken != 0 {
        dev.raise_used();
    }
    Ok(taken)
}

/// What backs a virtio-blk device: a file, or a vector in a test.
pub trait SectorBackend {
    fn len_bytes(&self) -> u64;
    fn read_at(&mut self, offset: u64, out: &mut [u8]) -> bool;
    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool;
    fn flush(&mut self) -> bool;
}

/// Serves one virtio-blk request: header, data buffers, one status byte. Returns the number of
/// bytes written into the chain, for `push_used`.
///
/// Cost: one backend call per data buffer, straight between guest memory and the backend.
pub fn blk_serve<M: GuestMem, B: SectorBackend>(chain: &Chain, mem: &M, backend: &mut B) -> Result<u32, VirtioError> {
    let bufs = chain.bufs();
    let (Some(head), Some(tail)) = (bufs.first(), bufs.last()) else { return Err(VirtioError::BadChain) };
    if bufs.len() < 2 || head.device_writes || head.len as usize != BLK_REQ_HDR_LEN || !tail.device_writes || tail.len != 1 {
        return Err(VirtioError::BadChain);
    }
    let mut hdr = [0u8; BLK_REQ_HDR_LEN];
    mem.read(head.addr, &mut hdr)?;
    let kind = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let sector = u64::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15]]);
    let data = &bufs[1..bufs.len() - 1];
    let mut written = 0u32;
    let mut status = VIRTIO_BLK_S_OK;
    let mut offset = sector.saturating_mul(SECTOR_SIZE as u64);
    // A request is whole sectors; how the driver cuts it into buffers is its own business.
    let total: u64 = data.iter().map(|b| u64::from(b.len)).sum();
    match kind {
        VIRTIO_BLK_T_IN | VIRTIO_BLK_T_OUT if total % SECTOR_SIZE as u64 != 0 => status = VIRTIO_BLK_S_IOERR,
        VIRTIO_BLK_T_IN | VIRTIO_BLK_T_OUT => {
            for buf in data {
                let len = buf.len as usize;
                let host = mem.ptr(buf.addr, len).ok_or(VirtioError::BadGuestAddress)?;
                let in_range = offset.checked_add(len as u64).is_some_and(|end| end <= backend.len_bytes());
                let ok = in_range
                    && buf.device_writes == (kind == VIRTIO_BLK_T_IN)
                    && if kind == VIRTIO_BLK_T_IN {
                        backend.read_at(offset, unsafe { core::slice::from_raw_parts_mut(host, len) })
                    } else {
                        backend.write_at(offset, unsafe { core::slice::from_raw_parts(host, len) })
                    };
                if !ok {
                    status = VIRTIO_BLK_S_IOERR;
                    break;
                }
                if kind == VIRTIO_BLK_T_IN {
                    written += buf.len;
                }
                offset += len as u64;
            }
        }
        VIRTIO_BLK_T_FLUSH => {
            if !backend.flush() {
                status = VIRTIO_BLK_S_IOERR;
            }
        }
        _ => status = VIRTIO_BLK_S_UNSUPP,
    }
    mem.write(tail.addr, &[status])?;
    Ok(written + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::RefCell;
    use std::vec;
    use std::vec::Vec;

    /// Guest RAM: physical address = byte offset.
    struct Ram(RefCell<Vec<u64>>);

    impl Ram {
        fn base(&self) -> *mut u8 {
            self.0.borrow_mut().as_mut_ptr().cast()
        }
        fn len(&self) -> usize {
            self.0.borrow().len() * 8
        }
        fn put(&self, gpa: u64, data: &[u8]) {
            self.write(gpa, data).unwrap()
        }
        fn get(&self, gpa: u64, len: usize) -> Vec<u8> {
            let mut out = vec![0; len];
            self.read(gpa, &mut out).unwrap();
            out
        }
    }

    impl GuestMem for Ram {
        fn ptr(&self, gpa: u64, len: usize) -> Option<*mut u8> {
            let end = (gpa as usize).checked_add(len)?;
            (end <= self.len()).then(|| unsafe { self.base().add(gpa as usize) })
        }
    }

    /// The driver's view of the device: register access, with notifications remembered.
    struct Bus<'a> {
        dev: &'a RefCell<MmioDevice>,
        notified: RefCell<Vec<u32>>,
    }

    impl MmioBus for Bus<'_> {
        fn read32(&self, offset: u64) -> u32 {
            self.dev.borrow().read(offset, 4) as u32
        }
        fn write32(&self, offset: u64, value: u32) {
            if let MmioEffect::Notify(q) = self.dev.borrow_mut().write(offset, 4, u64::from(value)) {
                self.notified.borrow_mut().push(q);
            }
        }
        fn read_config8(&self, offset: u64) -> u8 {
            self.dev.borrow().read(reg::CONFIG + offset, 1) as u8
        }
    }

    struct Disk {
        bytes: Vec<u8>,
        flushes: u32,
    }

    impl SectorBackend for Disk {
        fn len_bytes(&self) -> u64 {
            self.bytes.len() as u64
        }
        fn read_at(&mut self, offset: u64, out: &mut [u8]) -> bool {
            out.copy_from_slice(&self.bytes[offset as usize..][..out.len()]);
            true
        }
        fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
            self.bytes[offset as usize..][..data.len()].copy_from_slice(data);
            true
        }
        fn flush(&mut self) -> bool {
            self.flushes += 1;
            true
        }
    }

    const QUEUE_GPA: u64 = 0x1000;
    const HDR_GPA: u64 = 0x4000; // 16-byte request headers, one per in-flight request
    const STATUS_GPA: u64 = 0x5000;
    const DATA_GPA: u64 = 0x8000;

    /// Device side of one notification: serve everything available. Returns requests served.
    fn device_run(dev: &RefCell<MmioDevice>, ram: &Ram, disk: &mut Disk) -> usize {
        let mut served = 0;
        let mut d = dev.borrow_mut();
        while let Some(chain) = d.queues[0].pop_avail(ram).unwrap() {
            let written = blk_serve(&chain, ram, disk).unwrap();
            d.queues[0].push_used(ram, chain.head, written).unwrap();
            d.raise_used();
            served += 1;
        }
        served
    }

    #[test]
    fn virtio_split_queue_desc_chain_and_used_ring() {
        let ram = Ram(RefCell::new(vec![0u64; 0x2_0000 / 8]));
        let dev = RefCell::new(MmioDevice::new(2, VIRTIO_BLK_F_FLUSH, &(64u64).to_le_bytes(), 1));
        let bus = Bus { dev: &dev, notified: RefCell::new(Vec::new()) };
        let mut disk = Disk { bytes: vec![0; 64 * SECTOR_SIZE], flushes: 0 };

        // Handshake: probe, reset, feature negotiation, queue setup, DRIVER_OK.
        assert!(driver_probe(&bus, 2) && !driver_probe(&bus, 1), "the device id is checked");
        assert_eq!(driver_negotiate(&bus, 1, 0), Err(HalError::NotFound));
        let accepted = driver_negotiate(&bus, 2, VIRTIO_BLK_F_FLUSH | VIRTIO_NET_F_MAC).unwrap();
        assert_eq!(accepted, VIRTIO_BLK_F_FLUSH | VIRTIO_F_VERSION_1, "only offered features are accepted, version 1 always");
        assert_eq!((0..8).fold(0u64, |v, i| v | u64::from(bus.read_config8(i)) << (8 * i)), 64, "capacity in the config space");
        assert!(!dev.borrow().is_live());
        bus.write32(reg::QUEUE_NOTIFY, 0);
        assert!(bus.notified.borrow().is_empty(), "a notify before DRIVER_OK is ignored");
        bus.write32(reg::QUEUE_SEL, 1);
        assert_eq!(bus.read32(reg::QUEUE_NUM_MAX), 0, "a queue the device does not have");
        assert_eq!(driver_set_queue(&bus, 1, QUEUE_GPA), Err(HalError::Unsupported));
        let mut q = unsafe { DriverQueue::bind(ram.base().add(QUEUE_GPA as usize)) };
        driver_set_queue(&bus, 0, QUEUE_GPA).unwrap();
        assert_eq!(driver_set_queue(&bus, 0, QUEUE_GPA), Err(HalError::AlreadyMapped), "a ready queue is not set up twice");
        driver_start(&bus);
        assert!(dev.borrow().is_live());
        let dq = dev.borrow().queues[0];
        assert_eq!((dq.num, dq.desc_gpa, dq.avail_gpa, dq.used_gpa), (64, QUEUE_GPA, QUEUE_GPA + 1024, QUEUE_GPA + 2048));
        assert_eq!(q.num_free(), QUEUE_SIZE);

        // A three-descriptor request: header (device reads), data, status (device writes).
        let request = |q: &mut DriverQueue, slot: u64, kind: u32, sector: u64, len: u32| {
            ram.put(HDR_GPA + slot * 16, &blk_req_header(kind, sector));
            ram.put(STATUS_GPA + slot, &[0xFF]);
            q.add_chain(&[
                DescBuf { addr: HDR_GPA + slot * 16, len: 16, device_writes: false },
                DescBuf { addr: DATA_GPA + slot * 512, len, device_writes: kind == VIRTIO_BLK_T_IN },
                DescBuf { addr: STATUS_GPA + slot, len: 1, device_writes: true },
            ])
        };

        // 200 write-then-read round trips: the rings wrap past 64 three times over.
        for i in 0..200u64 {
            let sector = i % 64;
            let pattern: Vec<u8> = (0..512).map(|b| (b as u64 * 7 + i) as u8).collect();
            ram.put(DATA_GPA, &pattern);
            let head = request(&mut q, 0, VIRTIO_BLK_T_OUT, sector, 512).unwrap();
            assert_eq!(q.num_free(), QUEUE_SIZE - 3);
            bus.write32(reg::QUEUE_NOTIFY, 0);
            assert_eq!(device_run(&dev, &ram, &mut disk), 1);
            assert_eq!(driver_ack_interrupt(&bus), INT_USED_RING);
            assert_eq!(driver_ack_interrupt(&bus), 0, "the cause is cleared by the ack");
            assert_eq!(q.pop_used(), Some((head, 1)), "a write returns one byte: the status");
            assert_eq!(ram.get(STATUS_GPA, 1), [VIRTIO_BLK_S_OK]);
            assert_eq!(q.pop_used(), None);

            ram.put(DATA_GPA, &[0u8; 512]);
            let head = request(&mut q, 0, VIRTIO_BLK_T_IN, sector, 512).unwrap();
            assert_eq!(device_run(&dev, &ram, &mut disk), 1);
            assert_eq!(q.pop_used(), Some((head, 513)), "a read returns the data and the status");
            assert_eq!(ram.get(DATA_GPA, 512), pattern, "request {i}: the sector reads back");
            assert_eq!(q.num_free(), QUEUE_SIZE, "request {i}: every descriptor came back");
        }
        assert_eq!(bus.notified.borrow().len(), 200);

        // A full queue: 21 requests of 3 take 63 descriptors; the 22nd does not fit.
        let heads: Vec<u16> = (0..21).map(|slot| request(&mut q, slot, VIRTIO_BLK_T_IN, slot, 512).unwrap()).collect();
        assert_eq!(q.num_free(), 1);
        assert_eq!(request(&mut q, 21, VIRTIO_BLK_T_IN, 0, 512), None, "no room is an answer, not a corrupted ring");
        assert_eq!(device_run(&dev, &ram, &mut disk), 21);
        let done: Vec<u16> = core::iter::from_fn(|| q.pop_used()).map(|(head, _)| head).collect();
        assert_eq!(done, heads, "requests come back in the order they were served");
        assert_eq!(q.num_free(), QUEUE_SIZE, "0 leaked descriptors");

        // Flush, an unknown request type and an out-of-range sector each get their status.
        let two = |q: &mut DriverQueue, kind: u32| {
            ram.put(HDR_GPA, &blk_req_header(kind, 0));
            q.add_chain(&[DescBuf { addr: HDR_GPA, len: 16, device_writes: false }, DescBuf { addr: STATUS_GPA, len: 1, device_writes: true }]).unwrap()
        };
        two(&mut q, VIRTIO_BLK_T_FLUSH);
        device_run(&dev, &ram, &mut disk);
        assert_eq!((disk.flushes, ram.get(STATUS_GPA, 1)[0], q.pop_used().map(|u| u.1)), (1, VIRTIO_BLK_S_OK, Some(1)));
        two(&mut q, 99);
        device_run(&dev, &ram, &mut disk);
        assert_eq!((ram.get(STATUS_GPA, 1)[0], q.pop_used().is_some()), (VIRTIO_BLK_S_UNSUPP, true));
        request(&mut q, 0, VIRTIO_BLK_T_IN, 64, 512).unwrap();
        device_run(&dev, &ram, &mut disk);
        assert_eq!((ram.get(STATUS_GPA, 1)[0], q.pop_used().map(|u| u.1)), (VIRTIO_BLK_S_IOERR, Some(1)), "a read past the end fails");
        // A sector cut into unequal buffers (a buffer that straddles pages) is one request.
        ram.put(DATA_GPA, &(0..512).map(|b| (b * 3) as u8).collect::<Vec<u8>>());
        ram.put(HDR_GPA, &blk_req_header(VIRTIO_BLK_T_OUT, 9));
        let split = |q: &mut DriverQueue, first: u32| {
            q.add_chain(&[
                DescBuf { addr: HDR_GPA, len: 16, device_writes: false },
                DescBuf { addr: DATA_GPA, len: first, device_writes: false },
                DescBuf { addr: DATA_GPA + u64::from(first), len: 512 - first, device_writes: false },
                DescBuf { addr: STATUS_GPA, len: 1, device_writes: true },
            ])
            .unwrap()
        };
        let head = split(&mut q, 100);
        assert_eq!(q.desc_addr(head), HDR_GPA, "a head names its first buffer");
        device_run(&dev, &ram, &mut disk);
        assert_eq!((ram.get(STATUS_GPA, 1)[0], q.pop_used().map(|u| u.0)), (VIRTIO_BLK_S_OK, Some(head)));
        assert_eq!(disk.bytes[9 * 512..10 * 512], ram.get(DATA_GPA, 512)[..], "both pieces landed in the sector");
        q.add_chain(&[DescBuf { addr: HDR_GPA, len: 16, device_writes: false }, DescBuf { addr: DATA_GPA, len: 100, device_writes: false }, DescBuf { addr: STATUS_GPA, len: 1, device_writes: true }]).unwrap();
        device_run(&dev, &ram, &mut disk);
        assert_eq!((ram.get(STATUS_GPA, 1)[0], q.pop_used().is_some()), (VIRTIO_BLK_S_IOERR, true), "a request that is not whole sectors is refused");
        assert_eq!(q.num_free(), QUEUE_SIZE);

        // A hostile driver: a chain that loops, and a buffer outside guest memory.
        let mut dq = dev.borrow().queues[0];
        let head = q.add_chain(&[DescBuf { addr: HDR_GPA, len: 16, device_writes: false }, DescBuf { addr: STATUS_GPA, len: 1, device_writes: true }]).unwrap();
        let second = u16::from_le_bytes(ram.get(QUEUE_GPA + u64::from(head) * 16 + 14, 2).try_into().unwrap());
        ram.put(QUEUE_GPA + u64::from(second) * 16 + 12, &VIRTQ_DESC_F_NEXT.to_le_bytes());
        ram.put(QUEUE_GPA + u64::from(second) * 16 + 14, &head.to_le_bytes());
        assert_eq!(dq.pop_avail(&ram).err(), Some(VirtioError::BadChain), "a looping chain ends");
        let far = Chain { head: 0, len: 2, bufs: { let mut b = [DescBuf::default(); QUEUE_SIZE]; b[0] = DescBuf { addr: 1 << 40, len: 16, device_writes: false }; b[1] = DescBuf { addr: STATUS_GPA, len: 1, device_writes: true }; b } };
        assert_eq!(blk_serve(&far, &ram, &mut disk), Err(VirtioError::BadGuestAddress));

        // Reset: the device forgets its queues, and a refused feature set never goes live.
        driver_reset(&bus);
        let d = *dev.borrow();
        assert_eq!((d.status, d.queues[0].ready, d.interrupt_status, d.device_id), (0, false, 0, 2));
        bus.write32(reg::STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        bus.write32(reg::DRIVER_FEATURES_SEL, 0);
        bus.write32(reg::DRIVER_FEATURES, 1 << 3);
        bus.write32(reg::STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK);
        assert_eq!(bus.read32(reg::STATUS) & STATUS_FEATURES_OK, 0, "features that were not offered are refused");
    }

    /// virtio-input: the driver keeps buffers out on the event queue, the device fills one per
    /// event, and nothing is lost or reordered when the driver runs out of buffers.
    #[test]
    fn input_queue_delivers_events() {
        const EVENT_GPA: u64 = 0x8000;
        let ram = Ram(RefCell::new(vec![0u64; 0x2_0000 / 8]));
        let dev = RefCell::new(MmioDevice::new(18, 0, &[], 2));
        let bus = Bus { dev: &dev, notified: RefCell::new(Vec::new()) };
        let event = |i: u32| VirtioInputEvent::new(if i % 4 == 3 { EV_SYN } else { EV_KEY }, 30 + i as u16, (i as i32 % 3) - 1);
        let post = |q: &mut DriverQueue, slot: u64| q.add_chain(&[DescBuf { addr: EVENT_GPA + slot * 8, len: INPUT_EVENT_LEN as u32, device_writes: true }]);

        assert_eq!(input_deliver(&mut dev.borrow_mut(), &ram, event(0)), Ok(false), "no event goes to a device that was not started");
        assert_eq!(driver_negotiate(&bus, 18, 0), Ok(VIRTIO_F_VERSION_1));
        let mut events = unsafe { DriverQueue::bind(ram.base().add(QUEUE_GPA as usize)) };
        let mut status = unsafe { DriverQueue::bind(ram.base().add(QUEUE_GPA as usize + QUEUE_MEM_LEN)) };
        driver_set_queue(&bus, INPUT_QUEUE_EVENT, QUEUE_GPA).unwrap();
        driver_set_queue(&bus, INPUT_QUEUE_STATUS, QUEUE_GPA + QUEUE_MEM_LEN as u64).unwrap();
        driver_start(&bus);
        assert_eq!(input_deliver(&mut dev.borrow_mut(), &ram, event(0)), Ok(false), "no buffer out: the event stays with the device");
        assert_eq!(driver_ack_interrupt(&bus), 0, "and no interrupt is raised for it");

        // 8 buffers out, 32 events: the device delivers 8, the driver takes them and posts
        // the buffers again, four times over.
        let heads: Vec<u16> = (0..8).map(|slot| post(&mut events, slot).unwrap()).collect();
        bus.write32(reg::QUEUE_NOTIFY, INPUT_QUEUE_EVENT);
        let mut pending: Vec<VirtioInputEvent> = (0..32).map(event).collect();
        let mut got = Vec::new();
        while !pending.is_empty() {
            let delivered = pending.iter().take_while(|&&ev| input_deliver(&mut dev.borrow_mut(), &ram, ev) == Ok(true)).count();
            assert_eq!(delivered, 8, "one event per buffer the driver has out");
            pending.drain(..delivered);
            assert_eq!(driver_ack_interrupt(&bus), INT_USED_RING);
            while let Some((head, len)) = events.pop_used() {
                assert_eq!(len as usize, INPUT_EVENT_LEN);
                let slot = heads.iter().position(|&h| h == head).expect("a buffer the driver posted") as u64;
                let bytes: [u8; INPUT_EVENT_LEN] = ram.get(EVENT_GPA + slot * 8, INPUT_EVENT_LEN).try_into().unwrap();
                got.push(VirtioInputEvent::from_le_bytes(bytes));
                assert_eq!(post(&mut events, slot), Some(head), "the freed descriptor carries the buffer again");
            }
        }
        assert_eq!(got, (0..32).map(event).collect::<Vec<_>>(), "32 events arrive whole and in order");
        assert_eq!(events.num_free(), QUEUE_SIZE - 8, "the 8 buffers are out again, nothing leaked");
        assert_eq!(VirtioInputEvent::new(EV_ABS, 0x35, -7).to_le_bytes(), [3, 0, 0x35, 0, 0xF9, 0xFF, 0xFF, 0xFF], "the wire format is little-endian");

        // A status report is taken and handed back; a buffer too small for an event is refused.
        status.add_chain(&[DescBuf { addr: EVENT_GPA + 0x100, len: 8, device_writes: false }]).unwrap();
        assert_eq!(input_drain_status(&mut dev.borrow_mut(), &ram), Ok(1));
        assert_eq!((status.pop_used(), status.num_free()), (Some((0, 0)), QUEUE_SIZE));
        while input_deliver(&mut dev.borrow_mut(), &ram, event(0)) == Ok(true) {}
        while events.pop_used().is_some() {}
        events.add_chain(&[DescBuf { addr: EVENT_GPA, len: 4, device_writes: true }]).unwrap();
        assert_eq!(input_deliver(&mut dev.borrow_mut(), &ram, event(0)), Err(VirtioError::BadChain));
    }
}
