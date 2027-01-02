//! Noncoherent 1:1 AXI DMA, independent of the RP1 PCIe inbound translation.
use super::{open, silence, Clock, Data, HalError, Partition, Platform, Wake, DMA_ORDER, HOST, SECTOR};
use crate::arch::arm64::{irq, mm_heap, mmu, sched_arm64, timer, Arm64};
use core::sync::atomic::{AtomicU32, Ordering};
use makepad_os_core::{drv::PhysMmio, hal::{Arch, IrqController}};

pub type SdStore = Partition<PhysMmio, Hardware>;

const LEN: usize = 0x260;

/// The controller's GIC INTID, 0 while completions are polled.
static LINE: AtomicU32 = AtomicU32::new(0);
/// Interrupts taken. The thread waiting for a transfer sleeps on this word.
static EVENTS: AtomicU32 = AtomicU32::new(0);

/// # Safety
/// The caller owns the eMMC2 host and maps its registers as Device memory at
/// `mmu::mmio_va(HOST)`. The timer and physical frame allocator are live.
pub unsafe fn probe(emmc2_hz: u32) -> Result<SdStore, HalError> {
    // SAFETY: the boot path mapped this register bank and transferred ownership.
    let host = unsafe { PhysMmio::new(mmu::mmio_va(HOST) as usize, LEN) };
    open(host, Hardware { pa: None }, emmc2_hz)
}

/// Lets waits sleep until the level-triggered line `intid` fires. Call after `probe`, which
/// leaves every signal of the controller disabled.
pub fn attach_irq(intid: u32) -> bool {
    let Some(gic) = irq::gic().filter(|gic| (32..gic.lines()).contains(&intid)) else { return false };
    LINE.store(intid, Ordering::Release);
    gic.enable(intid);
    true
}

pub fn handle_irq(intid: u32) -> bool {
    if intid != LINE.load(Ordering::Acquire) { return false; }
    // SAFETY: attach_irq follows probe, whose mapping is permanent. SIGNAL_ENABLE has no read
    // side effects, and the waiting thread writes it again after every wake.
    silence(&unsafe { PhysMmio::new(mmu::mmio_va(HOST) as usize, LEN) });
    EVENTS.fetch_add(1, Ordering::Release);
    sched_arm64::futex_wake(EVENTS.as_ptr(), 1);
    true
}

fn irqs_on() -> bool {
    let saved = Arm64::disable_irqs();
    Arm64::restore_irqs(saved);
    saved == 0
}

pub struct Hardware {
    pa: Option<u64>,
}

impl Clock for Hardware {
    fn now_ns(&self) -> u64 { timer::monotonic_ns() }
    fn wait(&self, ns: u64) { timer::delay_us(ns.div_ceil(1000)); }
}

impl Platform for Hardware {
    fn reserve(&mut self) -> Option<u64> {
        self.pa = mm_heap::alloc_frames(DMA_ORDER);
        self.pa
    }

    fn publish(&mut self, table: &[u8], data: &Data<'_>) {
        let va = mmu::phys_to_virt(self.pa.unwrap());
        let payload = va + SECTOR as u64;
        // SAFETY: the owned allocation contains a separate table sector and
        // BATCH bytes of payload. No command owns these pages before publish.
        unsafe { core::ptr::copy_nonoverlapping(table.as_ptr(), va as *mut u8, table.len()) };
        mmu::dcache_clean_range(va, table.len());
        match data {
            Data::Read(dst) => mmu::dcache_clean_invalidate_range(payload, dst.len()),
            Data::Write(src) => {
                // SAFETY: the external source and owned staging pages are disjoint.
                unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), payload as *mut u8, src.len()) };
                mmu::dcache_clean_range(payload, src.len());
            }
        }
    }

    fn receive(&mut self, dst: &mut [u8]) {
        let payload = mmu::phys_to_virt(self.pa.unwrap()) + SECTOR as u64;
        mmu::dcache_invalidate_range(payload, dst.len());
        // SAFETY: transfer completed. The controller filled all requested
        // sectors, and no caller can alias the private DMA allocation.
        unsafe { core::ptr::copy_nonoverlapping(payload as *const u8, dst.as_mut_ptr(), dst.len()) };
    }

    fn quarantine(&mut self) {
        // Reset did not complete. Keep the allocation out of the buddy until reboot.
        self.pa = None;
    }

    fn interrupts(&self) -> Option<u32> {
        let can_sleep = LINE.load(Ordering::Relaxed) != 0 && irqs_on()
            && sched_arm64::thread_current() != 0 && sched_arm64::thread_is_rt() == 0;
        can_sleep.then(|| EVENTS.load(Ordering::Acquire))
    }

    fn sleep(&self, seen: u32, ns: u64) -> Wake {
        const EINTR: i32 = -4;
        const ETIMEDOUT: i32 = -110;
        match sched_arm64::futex_wait(EVENTS.as_ptr(), seen, ns as i64) {
            ETIMEDOUT => Wake::Timeout,
            EINTR => {
                // The wait consumed a kick meant for the guest code that called into the kernel.
                sched_arm64::thread_kick(sched_arm64::thread_current());
                Wake::Cancelled
            }
            _ => Wake::Interrupt,
        }
    }

    fn detach_irq(&self) {
        let intid = LINE.swap(0, Ordering::AcqRel);
        if let Some(gic) = irq::gic() { gic.disable(intid); }
        kprintln!("[sdhci] INTID {} never fires, polling", intid);
    }
}

impl Drop for Hardware {
    fn drop(&mut self) {
        if let Some(pa) = self.pa { mm_heap::free_frames(pa, DMA_ORDER); }
    }
}
