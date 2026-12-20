//! VirtIO block device: one request at a time, on one queue.
//!
//! Only pinned driver-owned storage appears in descriptors. A caller can
//! decommit its pages without racing a device, even if a reset fails.
//! Cost: one copy and notification per chunk, normally 224 KiB.
//!
//! Attached by contract (`crate::drv`): the queue page is the device's for the whole
//! generation, the request pages only while a request is out, and its interrupt line is a
//! registered route. A request the device fails climbs the reset ladder; a device it does not
//! recover stays failed with its pages quarantined.

use super::VirtioMmio;
use crate::arch::x86_64::apic::PlatformIrqController;
use crate::arch::x86_64::time::monotonic_ns;
use crate::drv::{self, dma, irq::DEVICES, power, recovery};
use crate::mm::{self, phys_to_virt, vmm, PAGE_SIZE};
use crate::sched::futex::{futex_wait, futex_wake};
use crate::sched::mutex::KMutex;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::abi::{BootInfo, VIRTIO_ID_BLK};
use makepad_os_core::drv::dma::{DmaDirection, DmaLease};
use makepad_os_core::drv::irq::{Progress, RouteId};
use makepad_os_core::drv::lifecycle::{DriverLifecycle, FailReason, InitToken, ResetScope};
use makepad_os_core::drv::power::PowerLease;
use makepad_os_core::drv::resources::{DeviceId, Generation, Trigger};
use makepad_os_core::gpt::{self, DiskWindows, LbaRead, NsGeometry};
use makepad_os_core::hal::{HalError, IrqController, PhysAddr};
use makepad_os_core::safe_hw::poll_bounded;
use makepad_os_core::store::{BlockDevice, StoreSuperblock, STORE_BLOCK_SIZE};
use makepad_os_core::virtio::{
    blk_req_header, driver_ack_interrupt, driver_negotiate, driver_reset, driver_set_queue, driver_start, reg, DescBuf, DriverQueue, MmioBus, BLK_REQ_HDR_LEN,
    SECTOR_SIZE, VIRTIO_BLK_F_FLUSH, VIRTIO_BLK_S_OK, VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT,
};

const REQUEST_BYTES: usize = 56 * PAGE_SIZE as usize;
const RESET_TIMEOUT_NS: u64 = 1_000_000_000;
const POLL_NS: u64 = 10_000_000;
/// A request the device has not answered for this long is given up as an I/O error.
const REQUEST_TIMEOUT_NS: u64 = 10_000_000_000;
const SECTORS_PER_BLOCK: u64 = (STORE_BLOCK_SIZE / SECTOR_SIZE) as u64;

/// The block device in the driver contracts.
pub const DEVICE: DeviceId = DeviceId(0x0001_0000 | VIRTIO_ID_BLK);
/// A function reset (STATUS back to zero) is all a VirtIO-MMIO device offers.
const LADDER: [ResetScope; 1] = [ResetScope::Function];
/// Resets in a row before the device is given up.
const MAX_RESETS: u32 = 3;
/// How long a completion may wait for its interrupt: the waiter polls the ring this often.
pub const SERVICE_NS: u64 = POLL_NS;

static LIFECYCLE: DriverLifecycle = DriverLifecycle::new(DEVICE, MAX_RESETS);

struct Blk {
    bus: VirtioMmio,
    queue: DriverQueue,
    queue_phys: u64,
    /// Header and status in the first page, followed by pinned data pages.
    data_len: usize,
    dead: bool,
    dma: *mut u8,
    dma_phys: u64,
    dma_order: usize,
    sectors: u64,
    windows: Option<DiskWindows>,
    flush: bool,
    /// The attachment's current generation, and what it holds under it.
    generation: Generation,
    ring: Option<DmaLease>,
    buffer: Option<DmaLease>,
    power: Option<PowerLease>,
}

/// What a starting attachment holds, given back when it stops.
#[derive(Default)]
struct Held {
    power: Option<PowerLease>,
    queue: Option<PhysAddr>,
    dma: Option<(PhysAddr, usize)>,
    ring: Option<DmaLease>,
    buffer: Option<DmaLease>,
}

// SAFETY: the raw pointer addresses boot-lifetime pages owned by the
// driver. BLK gives one thread at a time access to the request and data.
unsafe impl Send for Blk {}

static BLK: KMutex<Option<Blk>, { makepad_os_core::lockdep::rank::KMUTEX_BLK_DEV }> = KMutex::new(None);
/// For the interrupt handler and `quiesce`, which must not take the mutex.
static MMIO_BASE: AtomicU64 = AtomicU64::new(0);
static GSI: AtomicU32 = AtomicU32::new(u32::MAX);
static BLOCKS: AtomicU64 = AtomicU64::new(0);
/// Counts interrupts; a waiting request sleeps on it.
static IRQ_SEQ: AtomicU32 = AtomicU32::new(0);

/// What the fatal path needs to write the crash extent without `BLK`, published once the
/// store mounted: the extent's first sector (0 until then: sectors of blocks 0..4 never hold
/// it) and length, the queue page, the request pages and how much of them carries data.
static CRASH_SECTOR: AtomicU64 = AtomicU64::new(0);
static CRASH_BLOCKS: AtomicU64 = AtomicU64::new(0);
static FATAL_QUEUE: AtomicU64 = AtomicU64::new(0);
static FATAL_DMA: AtomicU64 = AtomicU64::new(0);
static FATAL_DATA_LEN: AtomicU64 = AtomicU64::new(0);
/// Taken by the one fatal write of the boot.
static FATAL_LEASE: AtomicBool = AtomicBool::new(false);
/// A fatal request the device has not answered for this long is given up.
const FATAL_REQUEST_NS: u64 = 2_000_000_000;

/// The bottom half: acknowledge, wake the waiting request, and say whether the device had
/// anything to report.
#[cfg_attr(relax, makepad::irq_context)]
fn irq(_: Generation) -> Progress {
    let base = MMIO_BASE.load(Ordering::Acquire);
    let status = if base != 0 { driver_ack_interrupt(&VirtioMmio::at(base)) } else { 0 };
    IRQ_SEQ.fetch_add(1, Ordering::AcqRel);
    futex_wake(&IRQ_SEQ, u32::MAX);
    if status != 0 { Progress::Useful(1) } else { Progress::Empty }
}

/// Finds and starts the block device. Returns its size in 4 KiB blocks.
pub fn init(bi: &BootInfo) -> Result<u64, HalError> {
    let (bus, gsi) = VirtioMmio::find(bi, VIRTIO_ID_BLK)?;
    let init = drv::probe(&LIFECYCLE)?;
    let generation = init.generation();
    let mut held = Held::default();
    let mut blk = match start(bus, gsi, init, &mut held) {
        Ok(blk) => blk,
        Err(e) => {
            give_up(&bus, generation, held);
            return Err(e);
        }
    };
    let blocks = match blk.discover() {
        Ok(n) => n,
        Err(e) => {
            let (bus, generation) = (blk.bus, blk.generation);
            give_up(&bus, generation, blk.into_held());
            return Err(e);
        }
    };
    *BLK.lock() = Some(blk);
    BLOCKS.store(blocks, Ordering::Release);
    Ok(blocks)
}

fn grant(generation: Generation, bus: u64, len: u64) -> Result<DmaLease, HalError> {
    dma::grant(DEVICE, generation, &dma::IDENTITY_WINDOW, bus, len, DmaDirection::Bidirectional).map_err(|_| HalError::InvalidArg)
}

/// Everything up to the first request, under `init`'s generation. What it acquired is in
/// `held` when it fails.
fn start(bus: VirtioMmio, gsi: u32, init: InitToken, held: &mut Held) -> Result<Blk, HalError> {
    let generation = init.generation();
    held.power = Some(power::acquire(power::PLATFORM, DEVICE, generation).map_err(|_| HalError::Io)?);
    let route = RouteId(u16::try_from(gsi).map_err(|_| HalError::InvalidArg)?);
    let features = driver_negotiate(&bus, VIRTIO_ID_BLK, VIRTIO_BLK_F_FLUSH)?;
    let queue_frame = *held.queue.insert(mm::alloc_zeroed_frame().ok_or(HalError::OutOfMemory)?);
    // A fragmented allocator can still run the queue with smaller requests.
    let max_order = (REQUEST_BYTES / PAGE_SIZE as usize + 1).next_power_of_two().trailing_zeros() as usize;
    let (dma_frame, order) = *held.dma.insert((1..=max_order).rev()
        .find_map(|order| mm::alloc_zeroed_order(order).map(|pa| (pa, order))).ok_or(HalError::OutOfMemory)?);
    let ring = held.ring.insert(grant(generation, queue_frame.0, PAGE_SIZE)?);
    held.buffer = Some(grant(generation, dma_frame.0, PAGE_SIZE << order)?);
    // SAFETY: the zeroed queue page is exclusively ours and no device has it yet.
    let queue = unsafe { DriverQueue::bind(phys_to_virt(queue_frame.0)) };
    dma::to_device(ring).map_err(|_| HalError::Io)?;
    driver_set_queue(&bus, 0, queue_frame.0)?;
    MMIO_BASE.store(bus.base, Ordering::Release);
    DEVICES.attach(route, DEVICE, generation, Trigger::Edge, irq).map_err(|_| HalError::AlreadyMapped)?;
    driver_start(&bus);
    let sectors = capacity(&bus);
    GSI.store(gsi, Ordering::Release);
    drv::activate(&LIFECYCLE, init)?;
    let data_len = REQUEST_BYTES.min(((1 << order) - 1) * PAGE_SIZE as usize);
    Ok(Blk {
        bus, queue, queue_phys: queue_frame.0, data_len, dead: false,
        dma: phys_to_virt(dma_frame.0), dma_phys: dma_frame.0, dma_order: order, sectors, windows: None, flush: features & VIRTIO_BLK_F_FLUSH != 0,
        generation, ring: held.ring.take(), buffer: held.buffer.take(), power: held.power.take(),
    })
}

/// The attachment of `generation` failed before it served: stop the device and free its
/// pages, or keep them pinned and quarantined when the stop is not acknowledged.
fn give_up(bus: &VirtioMmio, generation: Generation, held: Held) {
    let stopped = reset(bus);
    if stopped {
        for lease in [held.ring, held.buffer].into_iter().flatten() {
            let _ = dma::reclaim(lease);
        }
    }
    if recovery::abandon(&LIFECYCLE, generation, FailReason::InitFailed, stopped) {
        MMIO_BASE.store(0, Ordering::Release);
        if let Some(frame) = held.queue { let _ = mm::free_order(frame, 0); }
        if let Some((frame, order)) = held.dma { let _ = mm::free_order(frame, order); }
        if let Some(lease) = held.power { let _ = power::release(lease); }
    } else {
        // Keep both allocations pinned and retry shutdown at kexec.
        MMIO_BASE.store(bus.base, Ordering::Release);
        kprintln!("[virtio-blk] reset failed during init, DMA pages quarantined");
    }
}

pub fn is_up() -> bool {
    BLOCKS.load(Ordering::Acquire) != 0
}

fn capacity(bus: &VirtioMmio) -> u64 {
    (0..8).fold(0u64, |v, i| v | u64::from(bus.read_config8(i)) << (8 * i))
}

/// STATUS returning to zero acknowledges that no queue is still live.
fn reset(bus: &VirtioMmio) -> bool {
    driver_reset(bus);
    poll_bounded(monotonic_ns, RESET_TIMEOUT_NS, 10_000_000,
        || Ok((bus.read32(reg::STATUS) == 0).then_some(())),
        || { vmm::service_shootdown(); core::hint::spin_loop(); }).is_ok()
}

/// No mutex after parking the other CPUs. The next kernel must never
/// inherit an active device writing into its memory.
pub fn quiesce() {
    let base = MMIO_BASE.swap(0, Ordering::AcqRel);
    if base != 0 {
        let gsi = GSI.load(Ordering::Acquire);
        if gsi != u32::MAX { PlatformIrqController.disable(gsi); }
        BLOCKS.store(0, Ordering::Release);
        if !reset(&VirtioMmio::at(base)) {
            crate::fatal(|w| { let _ = writeln!(w, "[virtio-blk] reset not acknowledged, DMA still possible"); });
        }
    }
}

/// Gives the fatal path the crash extent: `block_count` store blocks from `start_block`, which
/// must lie in the store's window.
pub fn publish_crash_extent(start_block: u64, block_count: u64) -> Result<(), HalError> {
    let guard = BLK.lock();
    let blk = guard.as_ref().ok_or(HalError::NotFound)?;
    let sector = VirtioPartition::Store.sector(blk, start_block, block_count as usize * STORE_BLOCK_SIZE)?;
    FATAL_QUEUE.store(blk.queue_phys, Ordering::Relaxed);
    FATAL_DMA.store(blk.dma_phys, Ordering::Relaxed);
    FATAL_DATA_LEN.store(blk.data_len as u64, Ordering::Relaxed);
    CRASH_BLOCKS.store(block_count, Ordering::Relaxed);
    CRASH_SECTOR.store(sector, Ordering::Release);
    Ok(())
}

/// Whether the fatal path may write the crash extent here.
pub fn crash_extent_published() -> bool {
    CRASH_SECTOR.load(Ordering::Acquire) != 0 && MMIO_BASE.load(Ordering::Acquire) != 0
}

/// The terminal lease on the device: the first caller of the boot gets it, without waiting.
pub fn try_acquire_fatal() -> bool {
    !FATAL_LEASE.swap(true, Ordering::AcqRel)
}

/// One polled request on a queue the fatal path rebuilt: no interrupt, no sleep, no lock.
fn fatal_request(bus: &VirtioMmio, queue: &mut DriverQueue, dma: u64, kind: u32, sector: u64, len: usize) -> bool {
    const STATUS_AT: usize = BLK_REQ_HDR_LEN;
    let va = phys_to_virt(dma);
    // SAFETY: the request pages are the driver's for the whole boot and the reset device no
    // longer reads or writes them.
    unsafe {
        core::ptr::copy_nonoverlapping(blk_req_header(kind, sector).as_ptr(), va, BLK_REQ_HDR_LEN);
        va.add(STATUS_AT).write_volatile(0xFF);
    }
    let mut chain = [DescBuf::default(); 3];
    chain[0] = DescBuf { addr: dma, len: BLK_REQ_HDR_LEN as u32, device_writes: false };
    chain[1] = DescBuf { addr: dma + PAGE_SIZE, len: len as u32, device_writes: false };
    let status = if len == 0 { 1 } else { 2 };
    chain[status] = DescBuf { addr: dma + STATUS_AT as u64, len: 1, device_writes: true };
    let Some(head) = queue.add_chain(&chain[..=status]) else { return false };
    bus.write32(reg::QUEUE_NOTIFY, 0);
    let start = monotonic_ns();
    loop {
        if let Some((done, _)) = queue.pop_used() {
            // SAFETY: the used descriptor hands the status byte back.
            return done == head && unsafe { va.add(STATUS_AT).read_volatile() } == VIRTIO_BLK_S_OK;
        }
        if monotonic_ns().wrapping_sub(start) > FATAL_REQUEST_NS {
            return false;
        }
        core::hint::spin_loop();
    }
}

/// Writes `data` (whole 4 KiB blocks) at `slot_offset_blocks` into the crash extent and flushes
/// it, polled, with interrupts off and no lock: whatever request was in flight is abandoned by
/// a device reset, and the queue is rebuilt in its own page before the write. Every other core
/// must be parked: a request of theirs would find the queue gone. The device is left serving
/// only this write; the machine resets next.
pub fn fatal_write_crash_slot(slot_offset_blocks: u64, data: &[u8]) -> bool {
    let (sector0, blocks) = (CRASH_SECTOR.load(Ordering::Acquire), CRASH_BLOCKS.load(Ordering::Relaxed));
    let base = MMIO_BASE.load(Ordering::Acquire);
    if sector0 == 0 || base == 0 || data.len() % STORE_BLOCK_SIZE != 0
        || slot_offset_blocks.checked_add((data.len() / STORE_BLOCK_SIZE) as u64).is_none_or(|end| end > blocks) || !try_acquire_fatal() {
        return false;
    }
    let bus = VirtioMmio::at(base);
    let (queue_phys, dma) = (FATAL_QUEUE.load(Ordering::Relaxed), FATAL_DMA.load(Ordering::Relaxed));
    let chunk = (FATAL_DATA_LEN.load(Ordering::Relaxed) as usize) / STORE_BLOCK_SIZE * STORE_BLOCK_SIZE;
    if chunk == 0 || !reset(&bus) {
        return false;
    }
    let Ok(features) = driver_negotiate(&bus, VIRTIO_ID_BLK, VIRTIO_BLK_F_FLUSH) else { return false };
    // SAFETY: the queue page is the driver's for the whole boot, and the device was just reset,
    // so it holds no reference to the old ring.
    let mut queue = unsafe { DriverQueue::bind(phys_to_virt(queue_phys)) };
    if driver_set_queue(&bus, 0, queue_phys).is_err() {
        return false;
    }
    driver_start(&bus);
    let mut sector = sector0 + slot_offset_blocks * SECTORS_PER_BLOCK;
    for src in data.chunks(chunk) {
        // SAFETY: the data pages follow the header page in the driver's pinned request memory,
        // `chunk` bytes of it; no request is outstanding.
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), phys_to_virt(dma + PAGE_SIZE), src.len()) };
        if !fatal_request(&bus, &mut queue, dma, VIRTIO_BLK_T_OUT, sector, src.len()) {
            return false;
        }
        sector += (src.len() / SECTOR_SIZE) as u64;
    }
    // A device without a write cache to flush has the data once the write is answered.
    features & VIRTIO_BLK_F_FLUSH == 0 || fatal_request(&bus, &mut queue, dma, VIRTIO_BLK_T_FLUSH, 0, 0)
}

fn recover(blk: &mut Blk) {
    // Rebuild every descriptor only after the old owner has acknowledged
    // reset. Never replay a possibly completed write.
    let bus = blk.bus;
    let Some(init) = recovery::reset_device(&LIFECYCLE, blk.generation, FailReason::DeviceFault, &LADDER, |_| reset(&bus)) else {
        return disable(blk);
    };
    let generation = init.generation();
    if let Err(e) = restart(blk, init) {
        kprintln!("[virtio-blk] restart after reset failed: {:?}", e);
        recovery::abandon(&LIFECYCLE, generation, FailReason::ResetFailed, false);
        disable(blk);
    }
}

/// The reset retired the old generation's leases and route: the same pages and line serve the
/// new one.
fn restart(blk: &mut Blk, init: InitToken) -> Result<(), HalError> {
    let generation = init.generation();
    blk.generation = generation;
    let ring = blk.ring.insert(grant(generation, blk.queue_phys, PAGE_SIZE)?);
    blk.buffer = Some(grant(generation, blk.dma_phys, PAGE_SIZE << blk.dma_order)?);
    let features = driver_negotiate(&blk.bus, VIRTIO_ID_BLK, VIRTIO_BLK_F_FLUSH)?;
    if (features & VIRTIO_BLK_F_FLUSH != 0) != blk.flush || capacity(&blk.bus) != blk.sectors {
        return Err(HalError::Unsupported);
    }
    // SAFETY: this boot-lifetime queue page is idle and exclusively ours.
    blk.queue = unsafe { DriverQueue::bind(phys_to_virt(blk.queue_phys)) };
    dma::to_device(ring).map_err(|_| HalError::Io)?;
    driver_set_queue(&blk.bus, 0, blk.queue_phys)?;
    let route = RouteId(GSI.load(Ordering::Acquire) as u16);
    DEVICES.attach(route, DEVICE, generation, Trigger::Edge, irq).map_err(|_| HalError::AlreadyMapped)?;
    driver_start(&blk.bus);
    drv::activate(&LIFECYCLE, init).map(drop)
}

/// Climbs the reset ladder as a failed request does, for the self-test. The generations before
/// and after, or `None` when the device was not recovered.
#[cfg(feature = "selftest")]
pub fn force_recovery() -> Option<(u64, u64)> {
    let mut guard = BLK.lock();
    let blk = guard.as_mut()?;
    let before = blk.generation.0;
    recover(blk);
    (!blk.dead).then_some((before, blk.generation.0))
}

/// No generation recovered the device: it serves nothing more, and its pages stay pinned.
fn disable(blk: &mut Blk) {
    blk.dead = true;
    BLOCKS.store(0, Ordering::Release);
    kprintln!("[virtio-blk] recovery failed, device disabled and DMA pages quarantined");
}

/// One request: header, optional pinned data, status. Sleeps until the device answers.
fn request(blk: &mut Blk, kind: u32, sector: u64, len: usize) -> Result<(), HalError> {
    if blk.dead { return Err(HalError::Io); }
    const STATUS_AT: usize = BLK_REQ_HDR_LEN;
    // SAFETY: the previous request completed or the queue was reset.
    unsafe {
        core::ptr::copy_nonoverlapping(blk_req_header(kind, sector).as_ptr(), blk.dma, BLK_REQ_HDR_LEN);
        blk.dma.add(STATUS_AT).write_volatile(0xFF);
    }
    let buffer = blk.buffer.as_ref().ok_or(HalError::Io)?;
    dma::to_device(buffer).map_err(|_| HalError::Io)?;
    let mut chain = [DescBuf::default(); 3];
    chain[0] = DescBuf { addr: blk.dma_phys, len: BLK_REQ_HDR_LEN as u32, device_writes: false };
    chain[1] = DescBuf { addr: blk.dma_phys + PAGE_SIZE, len: len as u32, device_writes: kind == VIRTIO_BLK_T_IN };
    let status = if len == 0 { 1 } else { 2 };
    chain[status] = DescBuf { addr: blk.dma_phys + STATUS_AT as u64, len: 1, device_writes: true };
    let head = blk.queue.add_chain(&chain[..=status]).ok_or(HalError::Io)?;
    let start = monotonic_ns();
    blk.bus.write32(reg::QUEUE_NOTIFY, 0);
    let result = poll_bounded(monotonic_ns, REQUEST_TIMEOUT_NS, 1_000_000, || {
        // An interrupt between this read and the sleep makes futex_wait return immediately.
        let seq = IRQ_SEQ.load(Ordering::Acquire);
        if let Some(done) = blk.queue.pop_used() { return Ok(Some(done)); }
        let left = REQUEST_TIMEOUT_NS.saturating_sub(monotonic_ns().wrapping_sub(start));
        if left > 0 { futex_wait(&IRQ_SEQ, seq, Some(left.min(POLL_NS))); }
        Ok(None)
    }, vmm::service_shootdown);
    let expected = 1 + if kind == VIRTIO_BLK_T_IN { len as u32 } else { 0 };
    if let Ok((done, written)) = result {
        if done == head && dma::to_cpu(buffer).is_ok() {
            // SAFETY: the used descriptor returns the status byte to us.
            if unsafe { blk.dma.add(STATUS_AT).read_volatile() } != VIRTIO_BLK_S_OK { return Err(HalError::Io); }
            if written == expected { return Ok(()); }
        }
    }
    kprintln!("[virtio-blk] request {} at sector {} invalid or timed out: {:?}, resetting", kind, sector, result);
    recover(blk);
    Err(HalError::Io)
}

impl LbaRead for Blk {
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), HalError> {
        if buf.len() % SECTOR_SIZE != 0 || sector.checked_add((buf.len() / SECTOR_SIZE) as u64).is_none_or(|end| end > self.sectors) {
            return Err(HalError::InvalidArg);
        }
        let mut at = sector;
        for dst in buf.chunks_mut(self.data_len) {
            request(self, VIRTIO_BLK_T_IN, at, dst.len())?;
            // SAFETY: the completed request returned the pinned pages to the driver.
            unsafe { core::ptr::copy_nonoverlapping(self.dma.add(PAGE_SIZE as usize), dst.as_mut_ptr(), dst.len()) };
            at += (dst.len() / SECTOR_SIZE) as u64;
        }
        Ok(())
    }
}

impl Blk {
    /// Hands the attachment's memory and leases back, for stopping it.
    fn into_held(self) -> Held {
        Held {
            power: self.power, queue: Some(PhysAddr(self.queue_phys)), dma: Some((PhysAddr(self.dma_phys), self.dma_order)),
            ring: self.ring, buffer: self.buffer,
        }
    }

    /// A rejected partition table must never become a writable raw disk. Only
    /// legacy Store images (or a blank self-test fixture) use raw addressing.
    fn discover(&mut self) -> Result<u64, HalError> {
        let ns = NsGeometry { lba_count: self.sectors, lba_shift: 9 };
        let mut scratch = [0; 2 * STORE_BLOCK_SIZE];
        self.read(0, &mut scratch)?;
        if scratch[510..512] == [0x55, 0xaa] || scratch[512..520] == gpt::GPT_SIGNATURE {
            let windows = gpt::examine_namespace_windows(self, gpt::NSID_NONE, &ns, &mut scratch)
                .map_err(|why| {
                    kprintln!("[virtio-blk] GPT refused: {:?}", why);
                    HalError::Corrupt
                })?;
            let blocks = windows.store.blocks_4k();
            self.windows = Some(windows);
            return Ok(blocks);
        }
        let blocks = self.sectors / SECTORS_PER_BLOCK;
        if scratch.chunks_exact(STORE_BLOCK_SIZE).enumerate()
            .any(|(slot, b)| StoreSuperblock::decode(b, slot as u64, blocks).is_some()) {
            return Ok(blocks);
        }
        #[cfg(feature = "selftest")]
        if scratch.iter().all(|&b| b == 0) { return Ok(blocks); }
        Err(HalError::NotFound)
    }
}

#[derive(Clone, Copy)]
pub enum VirtioPartition {
    Store,
    Home,
}

pub use VirtioPartition::Store as VirtioBlk;

impl VirtioPartition {
    fn sector(self, blk: &Blk, block: u64, len: usize) -> Result<u64, HalError> {
        if blk.dead { return Err(HalError::Io); }
        match (self, &blk.windows) {
            (Self::Store, Some(w)) => w.store.block_range(block, len),
            (Self::Home, Some(w)) => w.home.as_ref().ok_or(HalError::NotFound)?.block_range(block, len),
            (Self::Home, None) => Err(HalError::NotFound),
            (Self::Store, None) => {
                if len % STORE_BLOCK_SIZE != 0 ||
                    block.checked_add((len / STORE_BLOCK_SIZE) as u64).is_none_or(|end| end > blk.sectors / SECTORS_PER_BLOCK) {
                    return Err(HalError::InvalidArg);
                }
                Ok(block * SECTORS_PER_BLOCK)
            }
        }
    }
}

impl BlockDevice for VirtioPartition {
    fn block_count(&self) -> u64 {
        match self {
            Self::Store => BLOCKS.load(Ordering::Acquire),
            Self::Home => BLK.lock().as_ref().and_then(|b| b.windows.as_ref())
                .and_then(|w| w.home.as_ref()).map_or(0, gpt::WriteWindow::blocks_4k),
        }
    }

    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let mut guard = BLK.lock();
        let blk = guard.as_mut().ok_or(HalError::NotFound)?;
        let sector = self.sector(blk, start_block, buf.len())?;
        blk.read(sector, buf)
    }

    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        let mut guard = BLK.lock();
        let blk = guard.as_mut().ok_or(HalError::NotFound)?;
        let mut sector = self.sector(blk, start_block, buf.len())?;
        for src in buf.chunks(blk.data_len) {
            // SAFETY: no pending command and the initialized source is disjoint.
            unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), blk.dma.add(PAGE_SIZE as usize), src.len()) };
            request(blk, VIRTIO_BLK_T_OUT, sector, src.len())?;
            sector += (src.len() / SECTOR_SIZE) as u64;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), HalError> {
        let mut guard = BLK.lock();
        let blk = guard.as_mut().ok_or(HalError::NotFound)?;
        if blk.dead { return Err(HalError::Io); }
        if matches!(self, Self::Home) && blk.windows.as_ref().and_then(|w| w.home.as_ref()).is_none() {
            return Err(HalError::NotFound);
        }
        if !blk.flush { return Ok(()); }
        request(blk, VIRTIO_BLK_T_FLUSH, 0, 0)
    }
}
