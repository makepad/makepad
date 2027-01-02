use makepad_os_core::{abi::{pal_absent, FramebufferInfo, H264EncodeRequest, PalClockPageInfo, PalLeaseSubmit, PalLeaseToken, VirtioInputEvent}, arm64::PteFlags, hal::HalError, ota_phrase::{OtaKeyText, OTA_KEY_PATHS}};
use super::{boot_store::with_store, pal_arm64::errno};

#[cfg(all(feature = "board-rpi5", any(feature = "board-rk3399", feature = "board-virt", feature = "board-apple")))]
compile_error!("board-rpi5 needs --no-default-features and cannot be combined with another board");
#[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
pub(super) mod rpi5;
#[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
pub(super) use rpi5::Board;

#[cfg(all(feature = "board-rk3566", any(feature = "board-rk3399", feature = "board-virt", feature = "board-apple", feature = "board-rpi5")))]
compile_error!("board-rk3566 needs --no-default-features and cannot be combined with another board");
#[cfg(feature = "board-rk3566")]
pub(super) mod rk3566;
#[cfg(feature = "board-rk3566")]
pub(super) use rk3566::Board;

#[cfg(feature = "board-apple")]
mod apple;
#[cfg(feature = "board-apple")]
pub(super) use apple::Board;
#[cfg(feature = "board-apple")]
pub(super) use super::apple_mmu as vm;

#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
pub(super) mod rk3399;
#[cfg(all(feature = "board-rk3399", not(any(feature = "board-apple", feature = "board-virt"))))]
pub(super) use rk3399::Board;
#[cfg(not(feature = "board-apple"))]
pub(super) use super::mmu as vm;

#[cfg(all(feature = "board-virt", feature = "board-apple"))]
compile_error!("board-virt uses 4 KiB pages and cannot be combined with board-apple");
#[cfg(all(feature = "board-virt", not(feature = "board-apple")))]
mod virt;
#[cfg(all(feature = "board-virt", not(feature = "board-apple")))]
pub(super) use virt::VirtBoard as Board;
#[cfg(feature = "board-virt")]
pub(super) const TIMER_PPI_INTID: u32 = 27;

/// Operations used after the selected board has installed its page tables.
pub(super) trait Arm64Board {
    const LEAF: u64;
    /// Called under the RNG IRQ lock. Only bounded, allocation-free, lock-free draws are allowed.
    fn hw_trng_seed(_rng: &mut makepad_os_core::csprng::FastKeyErasureRng) {}
    fn translate(va: u64) -> Option<u64>;
    fn map_frame(va: u64, pa: u64, flags: PteFlags) -> Result<(), HalError>;
    /// Unmaps the range and frees the frames its pages own: how many.
    fn release_mmap_pages(base: u64, len: u64) -> u64;
    /// Frees the translation tables an unmap of `[base, base + len)` left empty (callers hold REGIONS).
    fn release_mmap_tables(base: u64, len: u64);
    fn protect_mmap_pages(base: u64, len: u64, flags: Option<PteFlags>, retain: bool) -> Result<(), HalError>;
    fn framebuffer() -> (FramebufferInfo, u64);
    fn poll_input_events(events: &mut [VirtioInputEvent], timeout_ns: i64) -> i64;
    fn reboot(mode: u32, boot_flags: u32) -> i32;
    fn dma_alloc(len: usize, flags: u32, out_va: *mut u64, out_dma: *mut u64) -> i32;
    fn release_dma_alias(va: u64, pa: u64, order: usize);
    /// Stores the device's OTA key file, whose text names `key`, and puts it in force where the
    /// board answers network updates itself. The file's store identity, or a negative errno.
    fn put_ota_key(file: &[u8], _key: &OtaKeyText) -> Result<u64, i32> {
        with_store(|s| { let ident = s.put_kv_ident(OTA_KEY_PATHS[0], file)?; s.flush()?; Ok(ident) }).map_err(|e| -errno(e))
    }
    /// The hardware H.264 encoder's identity word, 0 without one.
    fn h264_encoder_id() -> u32 { 0 }
    /// Codes a picture in DMA memory that goes on for `len` bytes; at most `cap` bytes reach
    /// `emit` as (offset, bytes). The length and whether it is an IDR, or a negative errno.
    fn h264_encode(_req: &H264EncodeRequest, _len: u64, _cap: usize, _emit: &mut dyn FnMut(usize, &[u8]) -> bool) -> Result<(usize, bool), i32> { Err(-19) }
    // PAL version 26. A board that has one overrides it, and as the entry itself checks every
    // guest pointer and refuses Hard-RT threads where it can wait.
    fn platform_irq_attach(source: u32, trigger: u32, out_handle: *mut u32) -> i32 { pal_absent::platform_irq_attach(source, trigger, out_handle) }
    fn platform_irq_wait(handle: u32, last_seq: u32, timeout_ns: i64) -> i64 { pal_absent::platform_irq_wait(handle, last_seq, timeout_ns) }
    fn platform_irq_ack(handle: u32, seq: u32) -> i32 { pal_absent::platform_irq_ack(handle, seq) }
    fn lease_submit(req: *const PalLeaseSubmit) -> i32 { pal_absent::lease_submit(req) }
    fn lease_return(token: *const PalLeaseToken, op: u32) -> i32 { pal_absent::lease_return(token, op) }
    fn clock_page_info(out: *mut PalClockPageInfo) -> i32 { pal_absent::clock_page_info(out) }
    fn rt_channel_try_submit(channel: u32, msg: *const u8, len: usize) -> i32 { pal_absent::rt_channel_try_submit(channel, msg, len) }
    fn rt_channel_poll(channel: u32, out: *mut u8, cap: usize) -> i64 { pal_absent::rt_channel_poll(channel, out, cap) }
}
