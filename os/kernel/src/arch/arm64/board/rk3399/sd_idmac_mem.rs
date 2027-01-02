//! One boot-lifetime SD transfer window. Only its descriptor page has a non-cacheable alias.
//! The store lock serializes SD commands. The lease gives one host exclusive CPU access
//! to the buffer and descriptors; retiring a lease reserves the frames for the rest of boot.

use super::{mm_heap, mmu, rk3399_boot::soc_mmio};
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use makepad_os_rk3399_soc::dwmmc::{
    IdmacDesc, IdmacMemory, BMOD, BMOD_SWR, CTRL, CTRL_ALL_RESETS, CTRL_DMA_ENABLE,
    CTRL_INT_ENABLE, CTRL_USE_IDMAC, DMA_MIN_BYTES, IDINTEN, IDSTS, IDSTS_CLEAR, INTMASK, RINTSTS,
    SDMMC_BASE,
};
use makepad_os_rk3399_soc::mmio::{poll_until, MmioSpace};

const BUF_ORDER: usize = mm_heap::order_for(DMA_MIN_BYTES, mm_heap::PAGE);
const _: () = assert!(mm_heap::PAGE << BUF_ORDER == DMA_MIN_BYTES);
const DESC_BYTES: usize = 4096;
const ABSENT: u8 = 0;
const FREE: u8 = 1;
const LEASED: u8 = 2;
const RETIRED: u8 = 3;
static STATE: AtomicU8 = AtomicU8::new(ABSENT);
static INIT_STARTED: AtomicBool = AtomicBool::new(false);
static QUALIFIED: AtomicBool = AtomicBool::new(false);
static DESC_PA: AtomicU64 = AtomicU64::new(0);
static DESC_VA: AtomicU64 = AtomicU64::new(0);
static BUF_PA: AtomicU64 = AtomicU64::new(0);
static BUF_VA: AtomicU64 = AtomicU64::new(0);

pub(super) fn init() -> bool {
    if INIT_STARTED.swap(true, Ordering::AcqRel) { return STATE.load(Ordering::Acquire) == FREE; }
    let Some(desc_pa) = mm_heap::alloc_frames_below(0, 1 << 32) else { return false; };
    let Ok(desc_va) = mmu::map_dma_nc(desc_pa, DESC_BYTES as u64) else {
        mm_heap::free_frames(desc_pa, 0);
        return false;
    };
    for i in 0..DESC_BYTES / 4 {
        // SAFETY: this new, aligned NC mapping is still private to initialization.
        unsafe { (desc_va as *mut u32).add(i).write_volatile(0); }
    }

    let buf_pa = mm_heap::alloc_frames_below(BUF_ORDER, 1 << 32);
    let Some(buf_pa) = buf_pa.filter(|&pa| pa <= (1 << 32) - DMA_MIN_BYTES as u64) else {
        if let Some(pa) = buf_pa { mm_heap::free_frames(pa, BUF_ORDER); }
        mmu::unmap_dma_nc(desc_va, DESC_BYTES as u64);
        mm_heap::free_frames(desc_pa, 0);
        return false;
    };
    let buf_va = mmu::phys_to_virt(buf_pa);
    // SAFETY: the entire contiguous allocation is exclusively owned and directly mapped.
    unsafe { (buf_va as *mut u8).write_bytes(0x5A, DMA_MIN_BYTES); }
    mmu::dcache_clean_invalidate_range(buf_va, DMA_MIN_BYTES);
    DESC_PA.store(desc_pa, Ordering::Relaxed);
    DESC_VA.store(desc_va, Ordering::Relaxed);
    BUF_PA.store(buf_pa, Ordering::Relaxed);
    BUF_VA.store(buf_va, Ordering::Relaxed);
    STATE.store(FREE, Ordering::Release);
    true
}

struct Lease { desc_pa: u64, desc_va: u64, buf_pa: u64, buf_va: u64 }

pub(super) fn lease_for_selftest() -> Option<Box<dyn IdmacMemory + Send>> {
    STATE.compare_exchange(FREE, LEASED, Ordering::AcqRel, Ordering::Acquire).ok()?;
    Some(Box::new(Lease {
        desc_pa: DESC_PA.load(Ordering::Relaxed), desc_va: DESC_VA.load(Ordering::Relaxed),
        buf_pa: BUF_PA.load(Ordering::Relaxed), buf_va: BUF_VA.load(Ordering::Relaxed),
    }))
}

pub(super) fn lease() -> Option<Box<dyn IdmacMemory + Send>> {
    if QUALIFIED.load(Ordering::Acquire) { lease_for_selftest() } else { None }
}

pub(super) fn mark_qualified() { QUALIFIED.store(true, Ordering::Release); }

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = STATE.compare_exchange(LEASED, FREE, Ordering::AcqRel, Ordering::Acquire);
    }
}

impl IdmacMemory for Lease {
    fn desc_bus(&self) -> u32 { self.desc_pa as u32 }
    fn desc_capacity(&self) -> usize { DESC_BYTES / size_of::<IdmacDesc>() }

    fn write_desc(&mut self, index: usize, d: IdmacDesc) {
        assert!(index < self.desc_capacity());
        // SAFETY: the index is in the leased NC page. The engine is reset while
        // building the chain. The barrier in begin_device_write precedes its start.
        unsafe {
            let p = (self.desc_va as *mut u32).add(4 * index);
            p.add(1).write_volatile(d.des1);
            p.add(2).write_volatile(d.des2);
            p.add(3).write_volatile(d.des3);
            p.write_volatile(d.des0);
        }
    }

    fn read_desc0(&self, index: usize) -> u32 {
        assert!(index < self.desc_capacity());
        // SAFETY: order the observation of completion before the NC descriptor load.
        unsafe { core::arch::asm!("dsb osh", options(nostack, preserves_flags)) };
        // SAFETY: first aligned word of an in-bounds device-owned descriptor.
        unsafe { (self.desc_va as *const u32).add(4 * index).read_volatile() }
    }

    fn buf_bus(&self) -> u32 { self.buf_pa as u32 }
    fn buf_len(&self) -> usize { DMA_MIN_BYTES }

    fn fill(&mut self, byte: u8) {
        // SAFETY: qualification poisons the leased allocation between transfers.
        unsafe { (self.buf_va as *mut u8).write_bytes(byte, DMA_MIN_BYTES); }
    }
    fn begin_device_write(&mut self, len: usize) {
        mmu::dcache_clean_invalidate_range(self.buf_va, len.min(DMA_MIN_BYTES));
        super::rk3399_sd::dma_begins();
    }
    fn begin_device_read(&mut self, data: &[u8]) {
        assert!(data.len() <= DMA_MIN_BYTES);
        // SAFETY: the engine is reset, and the private DMA allocation holds the data's length
        // and cannot alias it.
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), self.buf_va as *mut u8, data.len()); }
        mmu::dcache_clean_invalidate_range(self.buf_va, data.len());
        super::rk3399_sd::dma_begins();
    }
    fn finish_device_write(&mut self, out: &mut [u8]) {
        let n = out.len().min(DMA_MIN_BYTES);
        // SAFETY: order the observed device completion before invalidating cached data.
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)); }
        mmu::dcache_invalidate_range(self.buf_va, n);
        // SAFETY: the engine has stopped. Both spans hold n bytes, and the private
        // DMA allocation cannot alias the caller's output.
        unsafe { core::ptr::copy_nonoverlapping(self.buf_va as *const u8, out.as_mut_ptr(), n); }
    }
    fn retire(&mut self) {
        QUALIFIED.store(false, Ordering::Release);
        STATE.store(RETIRED, Ordering::Release);
    }
}

pub(super) fn quiesce_for_handoff() -> bool {
    if STATE.load(Ordering::Acquire) == ABSENT { return true; }
    let io = soc_mmio();
    io.write32(SDMMC_BASE + INTMASK, 0);
    io.write32(SDMMC_BASE + IDINTEN, 0);
    io.write32(SDMMC_BASE + BMOD, 0);
    io.write32(
        SDMMC_BASE + CTRL,
        (io.read32(SDMMC_BASE + CTRL) & !(CTRL_USE_IDMAC | CTRL_DMA_ENABLE | CTRL_INT_ENABLE))
            | CTRL_ALL_RESETS,
    );
    io.write32(SDMMC_BASE + BMOD, BMOD_SWR);
    let reset = poll_until(&io, 10_000, || {
        io.read32(SDMMC_BASE + BMOD) & BMOD_SWR == 0 && io.read32(SDMMC_BASE + CTRL) & CTRL_ALL_RESETS == 0
    });
    io.write32(SDMMC_BASE + IDSTS, IDSTS_CLEAR);
    io.write32(SDMMC_BASE + RINTSTS, u32::MAX);
    reset.is_ok() && (io.read32(SDMMC_BASE + IDSTS) >> 13) & 0xF == 0
}
