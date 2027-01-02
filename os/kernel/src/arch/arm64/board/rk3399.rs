use super::{Arm64Board, FramebufferInfo, HalError, OtaKeyText, PteFlags, VirtioInputEvent};
use super::super::{mm_heap, mmu, pal_arm64::{DmaBuf, DMA}};
use super::super::{dho900_display, dho900_hw, ota_safe, pal_arm64::errno, vectors::uaccess, vepu};
use makepad_os_core::abi::{reboot_mode_check, H264EncodeRequest, DMA_FLAG_BELOW_4G, PLATFORM_IRQ_LEVEL};

/// The DHO900's console when the device tree names none.
pub const UART2_PA: u64 = 0xFF1A_0000;
/// The bank of the DHO900's fan: `GPIO4_A5`, active high.
pub const GPIO4_PA: u64 = 0xFF79_0000;
const FAN_BIT: u32 = 1 << 5;
const GPIO_SWPORTA_DR: u64 = 0x00;
const GPIO_SWPORTA_DDR: u64 = 0x04;

fn gpio4(off: u64) -> *mut u32 {
    (mmu::mmio_va(GPIO4_PA) + off) as *mut u32
}

/// Turns the cooling fan on: data bit latched high, then the pin made an output. Needs only
/// the device window; GPIO4's clock runs from reset and the pin's mux resets to GPIO.
pub fn fan_on_early() {
    for off in [GPIO_SWPORTA_DR, GPIO_SWPORTA_DDR] {
        // SAFETY: a register of the mapped device window; no other core or driver runs yet.
        unsafe { gpio4(off).write_volatile(gpio4(off).read_volatile() | FAN_BIT) }
    }
}

pub fn fan_is_on() -> bool {
    // SAFETY: as above, reads only.
    [GPIO_SWPORTA_DR, GPIO_SWPORTA_DDR].iter().all(|&off| unsafe { gpio4(off).read_volatile() } & FAN_BIT != 0)
}

pub(in crate::arch::arm64) struct Board;

impl Arm64Board for Board {
    const LEAF: u64 = mmu::PAGE_SIZE;

    fn hw_trng_seed(rng: &mut makepad_os_core::csprng::FastKeyErasureRng) {
        if let Some(trng) = super::super::rk3399_boot::hw_trng() {
            let _ = trng.mix_hardware_seed(rng);
        }
    }

    fn translate(va: u64) -> Option<u64> {
        mmu::translate(va)
    }

    fn map_frame(va: u64, pa: u64, flags: PteFlags) -> Result<(), HalError> {
        let frame = mm_heap::PAGE as u64;
        for off in (0..frame).step_by(Self::LEAF as usize) {
            if let Err(e) = mmu::map_page_owned(va + off, pa + off, flags, off + Self::LEAF == frame) {
                mmu::unmap_range_batched(va, off, |_| {});
                return Err(e);
            }
        }
        Ok(())
    }

    fn release_mmap_pages(base: u64, len: u64) -> u64 {
        let mut freed = 0;
        mmu::unmap_range_batched(base, len, |pa| { mm_heap::free_frames(pa & !((mm_heap::PAGE as u64) - 1), 0); freed += 1; });
        freed
    }

    fn release_mmap_tables(base: u64, len: u64) {
        mmu::prune_tables(base, len);
    }

    fn protect_mmap_pages(base: u64, len: u64, flags: Option<PteFlags>, retain: bool) -> Result<(), HalError> {
        if flags.is_none() && !retain { Self::release_mmap_pages(base, len); return Ok(()); }
        mmu::protect_range_batched(base, len, flags, retain, |pa| mm_heap::free_frames(pa & !((mm_heap::PAGE as u64) - 1), 0))
    }

    fn framebuffer() -> (FramebufferInfo, u64) {
        dho900_display::fb_info()
    }

    fn poll_input_events(events: &mut [VirtioInputEvent], timeout_ns: i64) -> i64 {
        dho900_hw::poll_input_events(events, timeout_ns) as i64
    }

    fn reboot(mode: u32, boot_flags: u32) -> i32 {
        if let Err(e) = reboot_mode_check(mode, boot_flags) { return e; }
        ota_safe::pal_reboot_mode(mode)
    }

    fn dma_alloc(len: usize, flags: u32, out_va: *mut u64, out_dma: *mut u64) -> i32 {
        let order = mm_heap::order_for(len, Self::LEAF as usize);
        let Some(pa) = mm_heap::alloc_frames(order) else { return -12 };
        if flags & DMA_FLAG_BELOW_4G != 0 && pa + ((Self::LEAF) << order) > 1 << 32 {
            // Every bank of this board is below 4 GiB; anything else is a bug worth refusing.
            mm_heap::free_frames(pa, order);
            return -12;
        }
        let bytes = Self::LEAF << order;
        // SAFETY: fresh frames through the direct map, zeroed before the NC alias exists.
        unsafe { core::ptr::write_bytes(mmu::phys_to_virt(pa) as *mut u8, 0, bytes as usize) };
        match mmu::map_dma_nc(pa, bytes) {
            Ok(va) => {
                let mut dma = DMA.lock();
                if dma.try_reserve_exact(1).is_err() {
                    drop(dma);
                    mmu::unmap_dma_nc(va, bytes);
                    mm_heap::free_frames(pa, order);
                    return -12;
                }
                dma.push(DmaBuf { va, pa, order, pins: 0 });
                drop(dma);
                // SAFETY: the PAL supplies two aligned kernel temporaries.
                unsafe {
                    out_va.write(va);
                    out_dma.write(pa);
                }
                0
            }
            Err(e) => {
                mm_heap::free_frames(pa, order);
                -errno(e)
            }
        }
    }

    fn release_dma_alias(va: u64, _pa: u64, order: usize) {
        mmu::unmap_dma_nc(va, Self::LEAF << order);
    }

    fn put_ota_key(file: &[u8], key: &OtaKeyText) -> Result<u64, i32> {
        ota_safe::put_ota_key(file, key)
    }

    /// One handle for each line of the guest's devices, by the interrupt's number. A guest that
    /// attaches again, as after a restart in place, takes it over.
    fn platform_irq_attach(source: u32, trigger: u32, out_handle: *mut u32) -> i32 {
        if !uaccess::guest_range_ok(out_handle as usize, 4) { return uaccess::EFAULT; }
        if trigger != PLATFORM_IRQ_LEVEL { return -19; }
        let Some(handle) = dho900_hw::guest_line(source) else { return -19 };
        // SAFETY: a checked guest range; a fault there is an error.
        match unsafe { uaccess::try_copy_to_guest(out_handle as usize, &handle.to_ne_bytes()) } {
            Ok(()) => 0,
            Err(e) => e,
        }
    }

    fn platform_irq_wait(handle: u32, last_seq: u32, timeout_ns: i64) -> i64 {
        dho900_hw::guest_line_wait(handle, last_seq, timeout_ns)
    }

    fn platform_irq_ack(handle: u32, _seq: u32) -> i32 {
        if dho900_hw::guest_line_ack(handle) { 0 } else { -19 }
    }

    fn h264_encoder_id() -> u32 {
        vepu::identity()
    }

    fn h264_encode(req: &H264EncodeRequest, len: u64, cap: usize, emit: &mut dyn FnMut(usize, &[u8]) -> bool) -> Result<(usize, bool), i32> {
        vepu::encode(req, len, cap, emit)
    }
}
