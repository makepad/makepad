use makepad_os_core::{abi::{FramebufferInfo, VirtioInputEvent}, arm64::PteFlags, hal::HalError};

#[cfg(all(feature = "board-rpi5", any(feature = "board-rk3399", feature = "board-virt", feature = "board-apple")))]
compile_error!("board-rpi5 needs --no-default-features and cannot be combined with another board");
#[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
pub(super) mod rpi5;
#[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
pub(super) use rpi5::Board;

#[cfg(feature = "board-apple")]
mod apple;
#[cfg(feature = "board-apple")]
pub(super) use apple::Board;
#[cfg(feature = "board-apple")]
pub(super) use super::apple_mmu as vm;

#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
mod rk3399;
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
}
