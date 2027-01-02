use super::{Arm64Board, FramebufferInfo, HalError, OtaKeyText, PteFlags, VirtioInputEvent};
use super::super::{mm_heap, mmu, pal_arm64::{errno, DmaBuf, DMA}};
use super::super::{apple_boot::{apple_hw, apple_jit}, apple_mmu};

pub(in crate::arch::arm64) struct Board;

impl Arm64Board for Board {
    const LEAF: u64 = makepad_os_apple_core::apple_silicon::PAGE_SIZE_16K as u64;

    fn hw_trng_seed(rng: &mut makepad_os_core::csprng::FastKeyErasureRng) {
        apple_jit::consume_boot_entropy(rng);
    }

    fn translate(va: u64) -> Option<u64> {
        apple_mmu::translate(va).map(|(pa, _)| pa)
    }

    fn map_frame(va: u64, pa: u64, flags: PteFlags) -> Result<(), HalError> {
        apple_mmu::map_page_owned(va, pa, flags, true)
    }

    fn release_mmap_pages(base: u64, len: u64) -> u64 {
        let mut freed = 0;
        apple_mmu::unmap_range_batched(base, len, |pa| { mm_heap::free_frames(pa, apple_mmu::PAGE_16K_ORDER); freed += 1; });
        freed
    }

    fn release_mmap_tables(base: u64, len: u64) {
        apple_mmu::prune_tables(base, len);
    }

    fn protect_mmap_pages(base: u64, len: u64, flags: Option<PteFlags>, retain: bool) -> Result<(), HalError> {
        apple_mmu::protect_range_batched(base, len, flags, retain, |pa| mm_heap::free_frames(pa, apple_mmu::PAGE_16K_ORDER))
    }

    fn framebuffer() -> (FramebufferInfo, u64) {
        apple_jit::boot_fb_info()
    }

    fn poll_input_events(events: &mut [VirtioInputEvent], timeout_ns: i64) -> i64 {
        apple_jit::poll_input_events(events, timeout_ns)
    }

    fn reboot(mode: u32, _boot_flags: u32) -> i32 {
        if mode != makepad_os_core::abi::REBOOT_NORMAL { return -22; }
        apple_jit::request_reboot();
        0
    }

    fn dma_alloc(len: usize, _flags: u32, out_va: *mut u64, out_dma: *mut u64) -> i32 {
        let order = mm_heap::order_for(len, mm_heap::PAGE);
        let Some(pa) = mm_heap::alloc_frames(order) else { return -12 };
        let bytes = Self::LEAF << order;
        let va = mmu::phys_to_virt(pa);
        // SAFETY: fresh frames in the direct map (write-back, matching Apple AGX UAT).
        unsafe { core::ptr::write_bytes(va as *mut u8, 0, bytes as usize) };
        apple_hw::dcache_clean_range(va, bytes as usize);
        DMA.lock().push(DmaBuf { va, pa, order, pins: 0 });
        unsafe {
            out_va.write(va);
            out_dma.write(pa);
        }
        0
    }

    fn put_ota_key(file: &[u8], key: &OtaKeyText) -> Result<u64, i32> {
        apple_jit::put_ota_key(file, key).map_err(|e| -errno(e))
    }

    fn release_dma_alias(_va: u64, _pa: u64, _order: usize) {}
}
