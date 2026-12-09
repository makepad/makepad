//! VirtIO block device: one request at a time, on one queue.
//!
//! A request names the caller's own memory by physical address (no bounce copy): the buffer is
//! walked page by page, physically adjacent pages share a descriptor. The caller sleeps until
//! the device's interrupt, and looks again every 10 ms in case an interrupt was lost.
//!
//! Cost: one device notification per 224 KiB transferred; one page-table walk per 4 KiB.

use super::{hook_irq, VirtioMmio};
use crate::arch::x86_64::apic::PlatformIrqController;
use crate::arch::x86_64::time::monotonic_ns;
use crate::mm::{self, phys_to_virt, vmm, PAGE_SIZE};
use crate::sched::futex::{futex_wait, futex_wake};
use crate::sched::mutex::KMutex;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use makepad_os_core::abi::{BootInfo, VIRTIO_ID_BLK};
use makepad_os_core::hal::{HalError, IrqController, PhysAddr};
use makepad_os_core::paging::PTE_WRITABLE;
use makepad_os_core::store::{BlockDevice, STORE_BLOCK_SIZE};
use makepad_os_core::virtio::{
    blk_req_header, driver_ack_interrupt, driver_negotiate, driver_reset, driver_set_queue, driver_start, reg, DescBuf, DriverQueue, MmioBus, BLK_REQ_HDR_LEN,
    QUEUE_SIZE, SECTOR_SIZE, VIRTIO_BLK_F_FLUSH, VIRTIO_BLK_S_OK, VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT,
};

/// Bytes per request: 56 pages, which is at most 57 data descriptors for an unaligned buffer,
/// plus header and status, inside the 64 of the queue.
const REQUEST_BYTES: usize = 56 * PAGE_SIZE as usize;
const MAX_SEGMENTS: usize = QUEUE_SIZE - 2;
const POLL_NS: u64 = 10_000_000;
/// A request the device has not answered for this long is given up as an I/O error.
const REQUEST_TIMEOUT_NS: u64 = 10_000_000_000;
const SECTORS_PER_BLOCK: u64 = (STORE_BLOCK_SIZE / SECTOR_SIZE) as u64;

struct Blk {
    bus: VirtioMmio,
    queue: DriverQueue,
    /// One page of device-visible memory: the request header at 0, the status byte at 16.
    dma: *mut u8,
    dma_phys: u64,
    sectors: u64,
    flush: bool,
}

// The raw pointer is the driver's own page.
unsafe impl Send for Blk {}

static BLK: KMutex<Option<Blk>, { makepad_os_core::lockdep::rank::KMUTEX_BLK_DEV }> = KMutex::new(None);
/// For the interrupt handler and `quiesce`, which must not take the mutex.
static MMIO_BASE: AtomicU64 = AtomicU64::new(0);
static GSI: AtomicU32 = AtomicU32::new(u32::MAX);
static BLOCKS: AtomicU64 = AtomicU64::new(0);
/// Counts interrupts; a waiting request sleeps on it.
static IRQ_SEQ: AtomicU32 = AtomicU32::new(0);

fn irq() {
    let base = MMIO_BASE.load(Ordering::Acquire);
    if base != 0 {
        driver_ack_interrupt(&VirtioMmio::at(base));
    }
    IRQ_SEQ.fetch_add(1, Ordering::AcqRel);
    futex_wake(&IRQ_SEQ, u32::MAX);
}

/// Finds and starts the block device. Returns its size in 4 KiB blocks.
pub fn init(bi: &BootInfo) -> Result<u64, HalError> {
    let (bus, gsi) = VirtioMmio::find(bi, VIRTIO_ID_BLK)?;
    let features = driver_negotiate(&bus, VIRTIO_ID_BLK, VIRTIO_BLK_F_FLUSH)?;
    let queue_frame = mm::alloc_zeroed_frame().ok_or(HalError::OutOfMemory)?;
    let Some(dma_frame) = mm::alloc_zeroed_frame() else {
        let _ = mm::free_order(queue_frame, 0);
        return Err(HalError::OutOfMemory);
    };
    let started = (|| {
        let queue = unsafe { DriverQueue::bind(phys_to_virt(queue_frame.0)) };
        driver_set_queue(&bus, 0, queue_frame.0)?;
        MMIO_BASE.store(bus.base, Ordering::Release);
        hook_irq(gsi, irq)?;
        Ok(queue)
    })();
    let queue = match started {
        Ok(queue) => queue,
        Err(e) => {
            driver_reset(&bus);
            MMIO_BASE.store(0, Ordering::Release);
            for frame in [queue_frame, dma_frame] {
                let _ = mm::free_order(frame, 0);
            }
            return Err(e);
        }
    };
    driver_start(&bus);
    let sectors = (0..8).fold(0u64, |v, i| v | u64::from(bus.read_config8(i)) << (8 * i));
    GSI.store(gsi, Ordering::Release);
    BLOCKS.store(sectors / SECTORS_PER_BLOCK, Ordering::Release);
    *BLK.lock() = Some(Blk { bus, queue, dma: phys_to_virt(dma_frame.0), dma_phys: dma_frame.0, sectors, flush: features & VIRTIO_BLK_F_FLUSH != 0 });
    Ok(sectors / SECTORS_PER_BLOCK)
}

pub fn is_up() -> bool {
    BLOCKS.load(Ordering::Acquire) != 0
}

/// Resets the device and masks its interrupt, without waiting for anyone (kexec).
pub fn quiesce() {
    let base = MMIO_BASE.swap(0, Ordering::AcqRel);
    if base != 0 {
        driver_reset(&VirtioMmio::at(base));
        PlatformIrqController.disable(GSI.load(Ordering::Acquire));
        BLOCKS.store(0, Ordering::Release);
    }
}

/// One request: header, the data segments, status. Sleeps until the device answers.
fn request(blk: &mut Blk, kind: u32, sector: u64, data: &[DescBuf]) -> Result<(), HalError> {
    const STATUS_AT: usize = BLK_REQ_HDR_LEN;
    let mut chain = [DescBuf::default(); QUEUE_SIZE];
    unsafe {
        core::ptr::copy_nonoverlapping(blk_req_header(kind, sector).as_ptr(), blk.dma, BLK_REQ_HDR_LEN);
        blk.dma.add(STATUS_AT).write_volatile(0xFF);
    }
    chain[0] = DescBuf { addr: blk.dma_phys, len: BLK_REQ_HDR_LEN as u32, device_writes: false };
    chain[1..=data.len()].copy_from_slice(data);
    chain[data.len() + 1] = DescBuf { addr: blk.dma_phys + STATUS_AT as u64, len: 1, device_writes: true };
    let head = blk.queue.add_chain(&chain[..data.len() + 2]).ok_or(HalError::Io)?;
    blk.bus.write32(reg::QUEUE_NOTIFY, 0);
    let deadline = monotonic_ns() + REQUEST_TIMEOUT_NS;
    loop {
        // Read the counter first: an interrupt between the look and the sleep changes it, and
        // the sleep returns at once.
        let seq = IRQ_SEQ.load(Ordering::Acquire);
        if let Some((done, _)) = blk.queue.pop_used() {
            if done != head {
                return Err(HalError::Io);
            }
            break;
        }
        if monotonic_ns() > deadline {
            kprintln!("[virtio-blk] request type {} at sector {} got no answer in {} s", kind, sector, REQUEST_TIMEOUT_NS / 1_000_000_000);
            return Err(HalError::Io);
        }
        futex_wait(&IRQ_SEQ, seq, Some(POLL_NS));
    }
    if unsafe { blk.dma.add(STATUS_AT).read_volatile() } == VIRTIO_BLK_S_OK {
        Ok(())
    } else {
        Err(HalError::Io)
    }
}

/// Reads or writes `len` bytes at `ptr`, starting at `sector`.
fn transfer(kind: u32, sector: u64, ptr: *mut u8, len: usize) -> Result<(), HalError> {
    if len % SECTOR_SIZE != 0 {
        return Err(HalError::InvalidArg);
    }
    let mut guard = BLK.lock();
    let blk = guard.as_mut().ok_or(HalError::NotFound)?;
    if sector.checked_add((len / SECTOR_SIZE) as u64).is_none_or(|end| end > blk.sectors) {
        return Err(HalError::InvalidArg);
    }
    let mut done = 0;
    while done < len {
        let chunk = (len - done).min(REQUEST_BYTES);
        let mut segments = [DescBuf::default(); MAX_SEGMENTS];
        let mut n = 0;
        let mut at = 0;
        while at < chunk {
            let va = ptr as u64 + (done + at) as u64;
            let piece = ((PAGE_SIZE - va % PAGE_SIZE) as usize).min(chunk - at);
            // Touch the page: a demand-paged buffer gets its frame now, before the device is
            // told the frame's address.
            let _ = unsafe { (va as *const u8).read_volatile() };
            let (pa, pte_bits, _) = vmm::translate(va).ok_or(HalError::InvalidArg)?;
            let pa: PhysAddr = pa;
            // The device writes a read straight into the frame: only through a mapping the
            // caller itself may write.
            if kind == VIRTIO_BLK_T_IN && pte_bits & PTE_WRITABLE == 0 {
                return Err(HalError::InvalidArg);
            }
            match segments[..n].last_mut() {
                Some(last) if last.addr + u64::from(last.len) == pa.0 => last.len += piece as u32,
                _ => {
                    segments[n] = DescBuf { addr: pa.0, len: piece as u32, device_writes: kind == VIRTIO_BLK_T_IN };
                    n += 1;
                }
            }
            at += piece;
        }
        request(blk, kind, sector + (done / SECTOR_SIZE) as u64, &segments[..n])?;
        done += chunk;
    }
    Ok(())
}

/// The block device as the store sees it: 4 KiB blocks.
#[derive(Clone, Copy)]
pub struct VirtioBlk;

impl BlockDevice for VirtioBlk {
    fn block_count(&self) -> u64 {
        BLOCKS.load(Ordering::Acquire)
    }

    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        if buf.len() % STORE_BLOCK_SIZE != 0 {
            return Err(HalError::InvalidArg);
        }
        transfer(VIRTIO_BLK_T_IN, start_block * SECTORS_PER_BLOCK, buf.as_mut_ptr(), buf.len())
    }

    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        if buf.len() % STORE_BLOCK_SIZE != 0 {
            return Err(HalError::InvalidArg);
        }
        transfer(VIRTIO_BLK_T_OUT, start_block * SECTORS_PER_BLOCK, buf.as_ptr() as *mut u8, buf.len())
    }

    fn flush(&mut self) -> Result<(), HalError> {
        let mut guard = BLK.lock();
        let blk = guard.as_mut().ok_or(HalError::NotFound)?;
        if !blk.flush {
            return Ok(()); // a device without a write cache
        }
        request(blk, VIRTIO_BLK_T_FLUSH, 0, &[])
    }
}
