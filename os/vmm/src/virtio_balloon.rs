// SPDX-License-Identifier: MIT OR Apache-2.0
//! virtio-balloon (VirtIO 1.2 §5.5): the guest gives RAM it does not use back to the host.
//!
//! * Free page reporting: the guest names free blocks on its own, and takes them back by using
//!   them. This keeps a VM near the RAM it really uses.
//! * The balloon: the host sets a target ([`VirtioBalloonDevice::set_target`]) and the guest
//!   takes that many pages out of its own use. It may take them back before it runs out of
//!   memory.
//!
//! Only demand RAM can go back, so the device exists where the hypervisor offers a
//! [`RamControl`]. The guest is untrusted: a request is checked whole, against its own RAM,
//! before any of it is acted on. All a guest can lose is what its own pages held.

use crate::guest_mem::GuestMemory;
use crate::snapshot::{SaveState, SnapError, StateReader};
use crate::virtio_mmio::{config_bytes, ChainReader, DescChain, QueueError, VirtioDevice, Virtqueue};
use crate::{validate_chain, validate_ring, RamControl};
use makepad_os_core::hv::{HvMemRange, HV_DISCARD_MAX};
use std::sync::Arc;

pub const VIRTIO_ID_BALLOON: u32 = 5;
pub const VIRTIO_BALLOON_F_DEFLATE_ON_OOM: u64 = 1 << 2;
pub const VIRTIO_BALLOON_F_REPORTING: u64 = 1 << 5;

/// The unit of page frame numbers and of the configuration, whatever the guest's page size.
const PFN_SIZE: u64 = 4096;
/// Page numbers handled at a time, however many a request has. Linux sends up to 256. A host page
/// larger than [`PFN_SIZE`] goes back only if one such part names all of it.
const PFNS: usize = 1024;
const INFLATE: usize = 0;
const DEFLATE: usize = 1;
/// The reporting queue is number 4 in the specification. Linux numbers only the queues it
/// uses, so without statistics and free page hints, which are not offered, it is number 2.
const REPORTING: [usize; 2] = [2, 4];
const QUEUES: usize = 5;
/// `num_pages` (the target) and `actual`, both little-endian.
const CONFIG_ACTUAL: u64 = 4;

pub struct VirtioBalloonDevice {
    ram: Arc<dyn RamControl>,
    target: u32,
    actual: u32,
    /// The driver has not been told of `target` yet.
    retarget: bool,
    /// Requests the hypervisor turned down. The guest does not notice: its pages stay.
    pub refused: u64,
}

impl VirtioBalloonDevice {
    pub fn new(ram: Arc<dyn RamControl>) -> Self {
        Self { ram, target: 0, actual: 0, retarget: false, refused: 0 }
    }

    pub fn ram(&self) -> &Arc<dyn RamControl> {
        &self.ram
    }

    /// Asks the guest to do without `bytes` of its RAM. The next poll of the device tells it.
    pub fn set_target(&mut self, bytes: u64) {
        let target = u32::try_from(bytes / PFN_SIZE).unwrap_or(u32::MAX);
        self.retarget |= target != self.target;
        self.target = target;
    }

    /// The RAM the guest says it does without now.
    pub fn ballooned_bytes(&self) -> u64 {
        u64::from(self.actual) * PFN_SIZE
    }

    /// Gives back the whole host pages in `ranges`, which are guest RAM.
    fn discard(&mut self, ranges: &[HvMemRange]) {
        let page = self.ram.page_size();
        let whole = ranges.iter().filter_map(|r| {
            let start = r.gpa.checked_next_multiple_of(page)?;
            let end = (r.gpa + r.len) / page * page;
            (start < end).then(|| HvMemRange { gpa: start, len: end - start })
        }).collect::<Vec<_>>();
        for batch in whole.chunks(HV_DISCARD_MAX) {
            if let Err(e) = self.ram.discard(batch) {
                if self.refused == 0 {
                    eprintln!("virtio-balloon: the hypervisor kept freed guest pages: {e:?}");
                }
                self.refused += 1;
            }
        }
    }

    fn report(&mut self, chain: &DescChain, mem: &GuestMemory) -> Result<(), QueueError> {
        validate_chain(chain, mem)?;
        if !chain.readable.is_empty() || chain.writable.iter().any(|s| s.len == 0 || (s.gpa | u64::from(s.len)) % PFN_SIZE != 0) {
            return Err(QueueError::BadChain);
        }
        let ranges = chain.writable.iter().map(|s| HvMemRange { gpa: s.gpa, len: s.len.into() }).collect::<Vec<_>>();
        self.discard(&ranges);
        Ok(())
    }

    /// Calls `f` with the page numbers of an inflate or deflate request, [`PFNS`] at a time. Any
    /// that is not guest RAM ends it.
    fn pfns(chain: &DescChain, mem: &GuestMemory, mut f: impl FnMut(&mut [u32])) -> Result<(), QueueError> {
        let mut left = validate_chain(chain, mem)?;
        // No guest has more pages to name than it has RAM.
        if !chain.writable.is_empty() || left % 4 != 0 || left / 4 > mem.ram_bytes() / PFN_SIZE {
            return Err(QueueError::BadChain);
        }
        let mut reader = ChainReader::new(&chain.readable);
        let (mut raw, mut pfns) = ([0; 4 * PFNS], [0; PFNS]);
        while left != 0 {
            let raw = &mut raw[..left.min(4 * PFNS as u64) as usize];
            reader.read(mem, raw)?;
            left -= raw.len() as u64;
            let pfns = &mut pfns[..raw.len() / 4];
            for (pfn, b) in pfns.iter_mut().zip(raw.chunks_exact(4)) {
                *pfn = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                if !mem.contains(u64::from(*pfn) * PFN_SIZE, PFN_SIZE) {
                    return Err(QueueError::BadChain);
                }
            }
            f(pfns);
        }
        Ok(())
    }

    fn inflate(&mut self, chain: &DescChain, mem: &GuestMemory) -> Result<(), QueueError> {
        // The whole request, before anything goes. A guest that changes it meanwhile only loses
        // other pages of its own.
        Self::pfns(chain, mem, |_| {})?;
        let mut ranges: Vec<HvMemRange> = Vec::new();
        Self::pfns(chain, mem, |pfns| {
            pfns.sort_unstable();
            ranges.clear();
            for pfn in pfns {
                let gpa = u64::from(*pfn) * PFN_SIZE;
                match ranges.last_mut() {
                    Some(last) if gpa < last.gpa + last.len => {}
                    Some(last) if last.gpa + last.len == gpa => last.len += PFN_SIZE,
                    _ => ranges.push(HvMemRange { gpa, len: PFN_SIZE }),
                }
            }
            self.discard(&ranges);
        })
    }
}

impl VirtioDevice for VirtioBalloonDevice {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_BALLOON
    }

    fn features(&self) -> u64 {
        VIRTIO_BALLOON_F_DEFLATE_ON_OOM | VIRTIO_BALLOON_F_REPORTING
    }

    fn queue_count(&self) -> usize {
        QUEUES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut config = [0; 8];
        config[..4].copy_from_slice(&self.target.to_le_bytes());
        config[4..].copy_from_slice(&self.actual.to_le_bytes());
        config_bytes(&config, offset, data);
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        if let (CONFIG_ACTUAL, Ok(actual)) = (offset, data.try_into()) {
            self.actual = u32::from_le_bytes(actual);
        }
    }

    fn take_config_change(&mut self) -> bool {
        std::mem::take(&mut self.retarget)
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut GuestMemory) -> Result<bool, QueueError> {
        for q in queues.iter().filter(|q| q.ready) {
            validate_ring(q, mem)?;
        }
        let mut used = false;
        for index in [INFLATE, DEFLATE].into_iter().chain(REPORTING) {
            let Some(queue) = queues.get_mut(index) else { continue };
            while let Some(chain) = queue.pop(mem)? {
                // The guest may use the pages again as soon as it gets the buffer back.
                match index {
                    INFLATE => self.inflate(&chain, mem)?,
                    // The next touch brings a page back. Only the request is checked.
                    DEFLATE => Self::pfns(&chain, mem, |_| {})?,
                    _ => self.report(&chain, mem)?,
                }
                queue.push_used(mem, chain.head, 0)?;
                used = true;
            }
        }
        Ok(used)
    }

    /// The target is the host's and outlives the driver.
    fn reset(&mut self) {
        self.actual = 0;
        self.retarget = false;
    }
}

impl SaveState for VirtioBalloonDevice {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        self.target.save(out)?;
        self.actual.save(out)?;
        self.retarget.save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.target.load(r)?;
        self.actual.load(r)?;
        self.retarget.load(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::test_driver::{bring_up, notify, TestQueue};
    use crate::virtio_mmio::{reg, status, MmioDevice, VirtioMmio, INT_CONFIG, INT_USED};
    use crate::MockRamControl;

    const RAM: u64 = 1 << 20;
    const HIGH: u64 = 1 << 32;
    const LIST: u64 = 0x2_0000;
    const PAGE: u64 = PFN_SIZE;

    struct Rig {
        ram: Arc<MockRamControl>,
        mem: GuestMemory,
        dev: VirtioMmio<VirtioBalloonDevice>,
        queues: Vec<TestQueue>,
    }

    impl Rig {
        fn new(page: u64) -> Self {
            let ram = Arc::new(MockRamControl::new(page));
            let mut mem = GuestMemory::new();
            mem.add_slot(0, Box::new(vec![0u8; RAM as usize])).unwrap();
            mem.add_slot(HIGH, Box::new(vec![0u8; RAM as usize])).unwrap();
            let mut dev = VirtioMmio::new(VirtioBalloonDevice::new(ram.clone()));
            let queues = bring_up(&mut dev, &mut mem, QUEUES, 0x1000);
            Self { ram, mem, dev, queues }
        }

        fn request(&mut self, queue: usize, buffers: &[(u64, u32, bool)]) -> Option<(u16, u32)> {
            self.queues[queue].push(&mut self.mem, buffers);
            assert!(notify(&mut self.dev, &mut self.mem, queue as u64));
            self.queues[queue].pop_used(&self.mem)
        }

        fn pfns(&mut self, queue: usize, pfns: &[u32]) -> Option<(u16, u32)> {
            for (i, pfn) in pfns.iter().enumerate() {
                self.mem.write_u32(LIST + 4 * i as u64, *pfn).unwrap();
            }
            self.request(queue, &[(LIST, 4 * pfns.len() as u32, false)])
        }

        fn discarded(&self) -> Vec<(u64, u64)> {
            self.ram.discarded.lock().unwrap().drain(..).map(|r| (r.gpa, r.len)).collect()
        }
    }

    #[test]
    fn free_blocks_go_back_on_the_linux_and_the_specified_queue() {
        let mut rig = Rig::new(PAGE);
        assert_eq!(rig.dev.mmio_read(reg::DEVICE_ID, 4), 5);
        for (queue, head) in [(2, 0), (4, 0)] {
            let buffers = [(0x4_0000, 0x1_0000, true), (HIGH + RAM - PAGE, PAGE as u32, true)];
            assert_eq!(rig.request(queue, &buffers), Some((head, 0)));
            assert_eq!(rig.discarded(), [(0x4_0000, 0x1_0000), (HIGH + RAM - PAGE, PAGE)]);
        }
        assert_eq!(rig.dev.mmio_read(reg::INTERRUPT_STATUS, 4) as u32, INT_USED);
        // The guest never waits for a hypervisor that keeps the pages.
        rig.ram.fail.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(rig.request(2, &[(0x4_0000, PAGE as u32, true)]).is_some());
        assert_eq!((rig.dev.device().refused, rig.discarded().len()), (1, 0));
    }

    #[test]
    fn inflate_joins_pages_and_deflate_only_checks_them() {
        let mut rig = Rig::new(PAGE);
        let high = (HIGH / PAGE) as u32;
        assert!(rig.pfns(INFLATE, &[0x42, 0x40, high, 0x41, 0x40, 0x50]).is_some());
        assert_eq!(rig.discarded(), [(0x4_0000, 3 * PAGE), (0x5_0000, PAGE), (HIGH, PAGE)]);
        assert!(rig.pfns(DEFLATE, &[0x40, 0x41]).is_some());
        assert_eq!(rig.discarded(), []);

        // A host with larger pages gets only those that are free as a whole.
        let mut rig = Rig::new(4 * PAGE);
        assert!(rig.pfns(INFLATE, &[0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x60]).is_some());
        assert_eq!(rig.discarded(), [(0x4_4000, 4 * PAGE)]);

        // More ranges than one hypervisor call takes.
        let mut rig = Rig::new(PAGE);
        let pfns = (0..HV_DISCARD_MAX as u32 + 1).map(|i| 0x40 + 2 * i).collect::<Vec<_>>();
        assert!(rig.pfns(INFLATE, &pfns).is_some());
        assert_eq!((rig.discarded().len(), rig.ram.calls.load(std::sync::atomic::Ordering::Relaxed)), (pfns.len(), 2));
    }

    #[test]
    fn a_request_outside_ram_changes_nothing_and_stops_the_device() {
        let good = (0x4_0000, PAGE as u32, true);
        let mmio = crate::guest_mem::VIRTIO_MMIO_BASE;
        let reports: &[&[(u64, u32, bool)]] = &[
            &[good, (RAM, PAGE as u32, true)],
            &[good, (RAM - PAGE, 2 * PAGE as u32, true)],
            &[good, (mmio, PAGE as u32, true)],
            &[good, (u64::MAX - PAGE + 1, PAGE as u32, true)],
            &[good, (0x5_0800, PAGE as u32, true)],
            &[good, (0x5_0000, 0x800, true)],
            &[good, (0x5_0000, 0, true)],
            &[(0x5_0000, PAGE as u32, false), good],
        ];
        let mut rigs = Vec::new();
        for buffers in reports {
            let mut rig = Rig::new(PAGE);
            assert_eq!(rig.request(2, buffers), None, "{buffers:x?}");
            rigs.push(rig);
        }
        for queue in [INFLATE, DEFLATE] {
            for pfn in [(RAM / PAGE) as u32, (mmio / PAGE) as u32, u32::MAX] {
                let mut rig = Rig::new(PAGE);
                assert_eq!(rig.pfns(queue, &[0x40, pfn]), None);
                rigs.push(rig);
            }
            // Half a number, more numbers than pages, a list the device should write, one outside RAM.
            for buffers in [(LIST, 6, false), (LIST, 0x1000, false), (LIST, 4, true), (RAM - 4, 8, false)] {
                let mut rig = Rig::new(PAGE);
                assert_eq!(rig.request(queue, &[buffers]), None);
                rigs.push(rig);
            }
        }
        for mut rig in rigs {
            assert_eq!(rig.discarded(), []);
            assert_ne!(rig.dev.status() & status::NEEDS_RESET, 0);
            assert_eq!(rig.dev.mmio_read(reg::INTERRUPT_STATUS, 4) as u32, INT_CONFIG);
        }
    }

    #[test]
    fn a_long_request_goes_back_in_parts_after_a_check_of_the_whole() {
        const LONG: u64 = 8 << 20;
        for (last, parts) in [(0u32, 2), (u32::MAX, 0)] {
            let mut rig = Rig::new(PAGE);
            rig.mem.add_slot(2 * HIGH, Box::new(vec![0u8; LONG as usize])).unwrap();
            // One full part, then seven more pages and `last`.
            let first = (2 * HIGH / PAGE) as u32;
            let pfns = (first..first + PFNS as u32 + 7).chain([last]).collect::<Vec<_>>();
            assert_eq!(rig.pfns(INFLATE, &pfns).is_some(), parts != 0);
            assert_eq!(rig.ram.calls.load(std::sync::atomic::Ordering::Relaxed), parts);
            let long = [(2 * HIGH, PFNS as u64 * PAGE), (0, PAGE), (2 * HIGH + PFNS as u64 * PAGE, 7 * PAGE)];
            assert_eq!(rig.discarded(), if parts == 0 { &[][..] } else { &long });
        }
    }

    #[test]
    fn a_ring_outside_ram_or_over_another_stops_the_device() {
        for (desc, avail) in [(0x1008, 0x2000), (0x1000, 0x1010), (RAM - 16, 0x2000), (u64::MAX - 15, 0x2000)] {
            let mut rig = Rig::new(PAGE);
            for (r, v) in [(reg::QUEUE_SEL, INFLATE as u64), (reg::QUEUE_READY, 0), (reg::QUEUE_DESC_LOW, desc & 0xffff_ffff),
                (reg::QUEUE_DESC_HIGH, desc >> 32), (reg::QUEUE_DRIVER_LOW, avail), (reg::QUEUE_READY, 1)] {
                rig.dev.mmio_write(r, 4, v, &mut rig.mem);
            }
            // Another queue's request does not get past it either.
            assert_eq!(rig.request(2, &[(0x4_0000, PAGE as u32, true)]), None, "{desc:#x} {avail:#x}");
            assert_eq!(rig.discarded(), []);
            assert_ne!(rig.dev.status() & status::NEEDS_RESET, 0);
        }
    }

    #[test]
    fn the_target_interrupts_the_driver_and_travels_in_a_snapshot() {
        let mut rig = Rig::new(PAGE);
        assert!(!rig.dev.poll(&mut rig.mem));
        rig.dev.device_mut().set_target(64 * PAGE + 1);
        assert!(rig.dev.poll(&mut rig.mem));
        assert_eq!(rig.dev.mmio_read(reg::INTERRUPT_STATUS, 4) as u32, INT_CONFIG);
        assert_eq!(rig.dev.mmio_read(reg::CONFIG, 4), 64);
        assert!(!rig.dev.poll(&mut rig.mem), "told once");
        // The target is not the guest's to write, and a register is written whole.
        rig.dev.mmio_write(reg::CONFIG, 4, 9, &mut rig.mem);
        rig.dev.mmio_write(reg::CONFIG + 4, 2, 9, &mut rig.mem);
        rig.dev.mmio_write(reg::CONFIG + 4, 4, 60, &mut rig.mem);
        assert_eq!((rig.dev.mmio_read(reg::CONFIG, 4), rig.dev.mmio_read(reg::CONFIG + 4, 4)), (64, 60));
        rig.dev.device_mut().set_target(32 * PAGE);
        let mut restored = VirtioMmio::new(VirtioBalloonDevice::new(rig.ram.clone()));
        crate::snapshot::round_trip(&rig.dev, &mut restored);
        assert_eq!(restored.device().ballooned_bytes(), 60 * PAGE);
        assert!(restored.poll(&mut rig.mem));
        assert_eq!(restored.mmio_read(reg::CONFIG, 4), 32);
        restored.mmio_write(reg::STATUS, 4, 0, &mut rig.mem);
        assert_eq!((restored.mmio_read(reg::CONFIG, 4), restored.device().ballooned_bytes()), (32, 0));
    }
}
