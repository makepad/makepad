//! Noncoherent 1:1 AXI DMA, independent of the RP1 PCIe inbound translation.
use super::{discover, Card, Clock, Data, HalError, Partition, Platform, DMA_ORDER, SECTOR};
use crate::arch::arm64::{mm_heap, mmu, timer};
use makepad_os_core::drv::PhysMmio;

pub type SdStore = Partition<PhysMmio, Hardware>;

/// # Safety
/// The caller owns the eMMC2 host and maps its registers as Device memory at
/// `mmu::mmio_va(host_pa)`. The timer and physical frame allocator are live.
pub unsafe fn probe(host_pa: u64, emmc2_hz: u32) -> Result<SdStore, HalError> {
    // SAFETY: the boot path mapped this register bank and transferred ownership.
    let host = unsafe { PhysMmio::new(mmu::mmio_va(host_pa) as usize, 0x260) };
    let mut card = Card::init(host, Hardware { pa: None }, emmc2_hz)?;
    let sectors = card.sectors;
    let window = discover(&mut card, sectors)?;
    Ok(Partition { host: card, window })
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
}

impl Drop for Hardware {
    fn drop(&mut self) {
        if let Some(pa) = self.pa { mm_heap::free_frames(pa, DMA_ORDER); }
    }
}
