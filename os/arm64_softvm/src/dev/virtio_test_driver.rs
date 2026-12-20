//! The guest driver's side of a VirtIO-MMIO queue, for device tests.
use super::virtio_mmio::*;
use crate::{GuestRam, VmAuditRing};
use alloc::vec::Vec;

pub struct TestQueue {
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
    pub size: u16,
    next_desc: u16,
    pub avail_idx: u16,
    used_seen: u16,
}

impl TestQueue {
    /// Rings at `base` (desc, avail, used 4 KiB apart).
    pub fn new(base: u64, size: u16) -> Self {
        Self { desc: base, avail: base + 0x1000, used: base + 0x2000, size, next_desc: 0, avail_idx: 0, used_seen: 0 }
    }

    pub fn write_desc(&self, ram: &mut GuestRam, index: u16, gpa: u64, len: u32, flags: u16, next: u16) {
        let entry = self.desc + 16 * u64::from(index);
        ram.try_write_u64(entry, gpa).unwrap();
        ram.try_write_u32(entry + 8, len).unwrap();
        ram.try_write_u16(entry + 12, flags).unwrap();
        ram.try_write_u16(entry + 14, next).unwrap();
    }

    /// Writes a chain of `(gpa, len, device_writable)` buffers and makes it available.
    pub fn push(&mut self, ram: &mut GuestRam, buffers: &[(u64, u32, bool)]) -> u16 {
        let head = self.next_desc;
        for (i, &(gpa, len, writable)) in buffers.iter().enumerate() {
            let index = (self.next_desc + i as u16) % self.size;
            let last = i + 1 == buffers.len();
            let flags = if writable { DESC_F_WRITE } else { 0 } | if last { 0 } else { DESC_F_NEXT };
            self.write_desc(ram, index, gpa, len, flags, (index + 1) % self.size);
        }
        self.next_desc = (self.next_desc + buffers.len() as u16) % self.size;
        self.publish(ram, head);
        head
    }

    /// Puts descriptor `head` in the available ring as it is.
    pub fn publish(&mut self, ram: &mut GuestRam, head: u16) {
        ram.try_write_u16(self.avail + 4 + 2 * u64::from(self.avail_idx % self.size), head).unwrap();
        self.avail_idx = self.avail_idx.wrapping_add(1);
        ram.try_write_u16(self.avail + 2, self.avail_idx).unwrap();
    }

    pub fn set_avail_flags(&self, ram: &mut GuestRam, flags: u16) {
        ram.try_write_u16(self.avail, flags).unwrap();
    }

    /// The next chain the device returned: its head and the bytes written.
    pub fn pop_used(&mut self, ram: &GuestRam) -> Option<(u16, u32)> {
        if ram.try_read_u16(self.used + 2).unwrap() == self.used_seen {
            return None;
        }
        let entry = self.used + 4 + 8 * u64::from(self.used_seen % self.size);
        self.used_seen = self.used_seen.wrapping_add(1);
        Some((ram.try_read_u32(entry).unwrap() as u16, ram.try_read_u32(entry + 4).unwrap()))
    }
}

/// Sets up queue `index` with `q`'s rings and marks it ready.
pub fn setup_queue<D: VirtioDevice>(dev: &mut VirtioMmio<D>, index: u64, q: &TestQueue) {
    dev.mmio_write(reg::QUEUE_SEL, 4, index);
    dev.mmio_write(reg::QUEUE_NUM, 4, u64::from(q.size));
    for (lo, addr) in [(reg::QUEUE_DESC_LOW, q.desc), (reg::QUEUE_DRIVER_LOW, q.avail), (reg::QUEUE_DEVICE_LOW, q.used)] {
        dev.mmio_write(lo, 4, addr & 0xffff_ffff);
        dev.mmio_write(lo + 4, 4, addr >> 32);
    }
    dev.mmio_write(reg::QUEUE_READY, 4, 1);
}

/// Accepts the offered features within `accept`, sets up `queues` queues of
/// `size` (at `rings + i * 0x4000`) and sets `DRIVER_OK`.
pub fn bring_up_features<D: VirtioDevice>(dev: &mut VirtioMmio<D>, queues: usize, rings: u64, size: u16, accept: u64) -> Vec<TestQueue> {
    assert_eq!(dev.mmio_read(reg::MAGIC, 4) as u32, MMIO_MAGIC);
    let s = |v: u32| u64::from(v);
    dev.mmio_write(reg::STATUS, 4, s(status::ACKNOWLEDGE | status::DRIVER));
    for sel in 0..2 {
        dev.mmio_write(reg::DEVICE_FEATURES_SEL, 4, sel);
        let bits = dev.mmio_read(reg::DEVICE_FEATURES, 4) & (accept >> (32 * sel)) & 0xffff_ffff;
        dev.mmio_write(reg::DRIVER_FEATURES_SEL, 4, sel);
        dev.mmio_write(reg::DRIVER_FEATURES, 4, bits);
    }
    dev.mmio_write(reg::STATUS, 4, s(status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK));
    assert_ne!(dev.status() & status::FEATURES_OK, 0, "features accepted");
    let out: Vec<TestQueue> = (0..queues).map(|i| TestQueue::new(rings + i as u64 * 0x4000, size)).collect();
    for (i, q) in out.iter().enumerate() {
        setup_queue(dev, i as u64, q);
    }
    dev.mmio_write(reg::STATUS, 4, s(status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK | status::DRIVER_OK));
    assert!(dev.is_live());
    out
}

/// [`bring_up_features`] accepting everything offered.
pub fn bring_up<D: VirtioDevice>(dev: &mut VirtioMmio<D>, queues: usize, rings: u64, size: u16) -> Vec<TestQueue> {
    bring_up_features(dev, queues, rings, size, u64::MAX)
}

/// Notifies queue 0 (ignored unless the device is live) and serves once
/// with a whole poll and an unlimited budget; the budget units spent.
pub fn kick<D: VirtioDevice>(dev: &mut VirtioMmio<D>, ram: &mut GuestRam, audit: &mut VmAuditRing, wall_ns: u64) -> u64 {
    dev.mmio_write(reg::QUEUE_NOTIFY, 4, 0);
    let (mut chains, mut budget) = (MAX_CHAINS_PER_POLL, u64::MAX);
    dev.service_bounded(ram, audit, wall_ns, &mut chains, &mut budget)
}
