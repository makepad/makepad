//! DMA memory for the Apple bring-up: frames of the heap's direct map (Normal, write-back
//! cacheable), handed to the driver crates through `drv::DmaAlloc`.
//!
//! * [`AppleDma`]: one 16 KiB-aligned run of frames per buffer, exactly as many as it needs,
//!   for DART page tables and for buffers behind a DART (`ApplePciDmaAlloc` gives them their
//!   IOVA).
//! * [`ArenaDma`]: buffers carved from one contiguous arena, for a device without a DART whose
//!   DMA an allowlist bounds (ANS2 behind its SART); its bus addresses are physical.
//!
//! Neither DARTs nor these masters are assumed to snoop the CPU's caches: every CPU write is
//! cleaned to the point of coherency after it lands and every CPU read cleans and invalidates
//! the bytes first, so a device sees what the CPU wrote and the CPU sees what the device wrote.
//! Cost: one `dc civac` per 64-byte line touched, per access.
use super::super::{mm_heap, mmu::phys_to_virt};
use super::apple_hw::dma_sync;
pub(super) use super::apple_m0_contract::ResidentMedia;
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use makepad_os_core::drv::{DmaAlloc, DmaMem};
use makepad_os_core::hal::HalError;

/// The device's (or DART's) page: buffers start on it and are a whole number of them.
pub const DMA_ALIGN: usize = 16384;
const _: () = assert!(DMA_ALIGN % mm_heap::PAGE == 0);

impl ResidentMedia {
    pub(super) fn drain(&self) {
        if self.close_and_drain(super::super::timer::monotonic_ns).is_err() {
            use core::fmt::Write;
            let _ = writeln!(super::apple_hw::LogWriter, "[media] outstanding callback during shutdown, retaining DMA until reset");
            super::apple_wdt::reboot_now(1);
        }
    }

    pub(super) fn take(&self) -> usize {
        self.drain();
        self.take_closed().expect("drained resident device")
    }
}

pub struct AppleDmaBuf {
    va: u64,
    pa: u64,
    len: usize,
    /// The frames of a standalone allocation, which outlives the wrapper once exposed, until
    /// DmaAlloc::free.
    frames: Option<usize>,
    exposed: AtomicBool,
    /// Video mappings share a pin with the setup transaction.
    pin: Option<Arc<VideoFrames>>,
}

impl Drop for AppleDmaBuf {
    fn drop(&mut self) {
        if let Some(frames) = self.frames {
            if !*self.exposed.get_mut() {
                mm_heap::free_exact(self.pa, frames);
            }
        }
    }
}

struct VideoFrames {
    pa: u64,
    frames: usize,
}

impl Drop for VideoFrames {
    fn drop(&mut self) {
        mm_heap::free_exact(self.pa, self.frames);
    }
}

/// Keep every frame through partial setup. Declare this before the DART guards
/// so their acknowledged shutdown precedes release even on an early return.
#[derive(Default)]
pub(super) struct VideoDma(Vec<Arc<VideoFrames>>);

impl VideoDma {
    /// A failed firmware launch must not cause a reboot loop. Refuse kexec and
    /// further video opens, retaining the abandoned engine's storage until reset.
    pub(super) fn quarantine() {
        super::apple_hw::mark_dma_owner(super::apple_hw::DMA_OWNER_VIDEO);
    }

    pub(super) fn quarantined() -> bool {
        super::apple_hw::dma_owners_outstanding() & super::apple_hw::DMA_OWNER_VIDEO != 0
    }

    pub(super) fn alloc(&mut self, bytes: usize) -> Result<AppleDmaBuf, HalError> {
        self.0.try_reserve(1).map_err(|_| HalError::OutOfMemory)?;
        let mut buf = AppleDma.alloc(bytes, false)?;
        let frames = buf.frames.take().ok_or(HalError::Io)?;
        let pin = Arc::new(VideoFrames { pa: buf.pa, frames });
        self.0.push(pin.clone());
        buf.pin = Some(pin);
        Ok(buf)
    }
}

impl Drop for VideoDma {
    fn drop(&mut self) {
        if Self::quarantined() {
            core::mem::forget(core::mem::take(&mut self.0));
        }
    }
}

impl AppleDmaBuf {
    fn span(&self, off: usize, n: usize) -> Option<u64> {
        off.checked_add(n).filter(|&end| end <= self.len).map(|_| self.va + off as u64)
    }
}

impl DmaMem for AppleDmaBuf {
    fn bus(&self) -> u64 {
        if let Some(pin) = &self.pin {
            return pin.pa;
        }
        self.exposed.store(true, Ordering::Relaxed);
        self.pa
    }
    fn len(&self) -> usize {
        self.len
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        let Some(at) = self.span(off, dst.len()) else { return };
        dma_sync(at, dst.len());
        // SAFETY: inside the buffer, checked above; the frames are ours.
        unsafe { core::ptr::copy_nonoverlapping(at as *const u8, dst.as_mut_ptr(), dst.len()) };
    }
    fn write(&self, off: usize, src: &[u8]) {
        let Some(at) = self.span(off, src.len()) else { return };
        // SAFETY: as `read`.
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), at as *mut u8, src.len()) };
        dma_sync(at, src.len());
    }
    fn r32(&self, off: usize) -> u32 {
        let Some(at) = self.span(off, 4).filter(|a| a % 4 == 0) else { return 0 };
        dma_sync(at, 4);
        // SAFETY: aligned and inside the buffer.
        unsafe { (at as *const u32).read_volatile() }
    }
    fn w32(&self, off: usize, v: u32) {
        let Some(at) = self.span(off, 4).filter(|a| a % 4 == 0) else { return };
        // SAFETY: as `r32`.
        unsafe { (at as *mut u32).write_volatile(v) };
        dma_sync(at, 4);
    }
    fn r64(&self, off: usize) -> u64 {
        let Some(at) = self.span(off, 8).filter(|a| a % 8 == 0) else { return 0 };
        dma_sync(at, 8);
        // SAFETY: as `r32`.
        unsafe { (at as *const u64).read_volatile() }
    }
    fn w64(&self, off: usize, v: u64) {
        let Some(at) = self.span(off, 8).filter(|a| a % 8 == 0) else { return };
        // SAFETY: as `r32`.
        unsafe { (at as *mut u64).write_volatile(v) };
        dma_sync(at, 8);
    }
}

/// Zeroed buffers of whole 16 KiB pages from the heap. Physical addresses are above 4 GiB on
/// every Apple SoC, so `below_4g` is refused: a device that needs it sits behind a DART.
#[derive(Clone, Copy, Default)]
pub struct AppleDma;

impl DmaAlloc for AppleDma {
    type Buf = AppleDmaBuf;
    fn alloc(&mut self, bytes: usize, below_4g: bool) -> Result<AppleDmaBuf, HalError> {
        let len = bytes.max(1).checked_next_multiple_of(DMA_ALIGN).ok_or(HalError::OutOfMemory)?;
        let frames = len / mm_heap::PAGE;
        let pa = mm_heap::alloc_exact(frames).ok_or(HalError::OutOfMemory)?;
        if below_4g && pa + len as u64 > 1 << 32 {
            mm_heap::free_exact(pa, frames);
            return Err(HalError::OutOfMemory);
        }
        let va = phys_to_virt(pa);
        // SAFETY: fresh frames of the direct map that nobody else holds.
        unsafe { core::ptr::write_bytes(va as *mut u8, 0, len) };
        dma_sync(va, len);
        Ok(AppleDmaBuf { va, pa, len, frames: Some(frames), exposed: AtomicBool::new(false), pin: None })
    }
    fn free(&mut self, mut buf: AppleDmaBuf) {
        *buf.exposed.get_mut() = false;
    }
}

/// One contiguous, 16 KiB-aligned run of heap frames, carved front to back. Clones share the
/// cursor, so the NVMe driver and its coprocessor's buffers come from the same allowlisted
/// range. A buffer is never reused; the whole arena goes back with [`ArenaDma::release`].
#[derive(Clone)]
pub struct ArenaDma {
    pa: u64,
    len: usize,
    order: usize,
    next: Arc<AtomicUsize>,
}

impl ArenaDma {
    pub fn new(bytes: usize) -> Result<Self, HalError> {
        let order = mm_heap::order_for(bytes, DMA_ALIGN);
        let pa = mm_heap::alloc_frames(order).ok_or(HalError::OutOfMemory)?;
        let len = mm_heap::PAGE << order;
        // SAFETY: fresh frames of the direct map.
        unsafe { core::ptr::write_bytes(phys_to_virt(pa) as *mut u8, 0, len) };
        dma_sync(phys_to_virt(pa), len);
        Ok(Self { pa, len, order, next: Arc::new(AtomicUsize::new(0)) })
    }
    pub fn range(&self) -> (u64, u64) {
        (self.pa, self.len as u64)
    }
    /// A physical run of `bytes` inside the arena, 16 KiB aligned.
    pub fn carve(&self, bytes: usize) -> Result<u64, HalError> {
        let len = bytes.max(1).checked_next_multiple_of(DMA_ALIGN).ok_or(HalError::OutOfMemory)?;
        // Only reserves disjoint storage. Publishing a buffer to hardware is a separate step.
        let at = self.next.try_update(Ordering::Relaxed, Ordering::Relaxed, |at| {
            at.checked_add(len).filter(|&end| end <= self.len)
        }).map_err(|_| HalError::OutOfMemory)?;
        Ok(self.pa + at as u64)
    }
    /// Gives the frames back. Only once the device can no longer reach them.
    pub fn release(self) {
        if Arc::try_unwrap(self.next).is_ok() {
            mm_heap::free_frames(self.pa, self.order);
        }
    }
}

impl DmaAlloc for ArenaDma {
    type Buf = AppleDmaBuf;
    fn alloc(&mut self, bytes: usize, below_4g: bool) -> Result<AppleDmaBuf, HalError> {
        if below_4g {
            return Err(HalError::OutOfMemory);
        }
        let pa = self.carve(bytes)?;
        let len = bytes.max(1).next_multiple_of(DMA_ALIGN);
        Ok(AppleDmaBuf { va: phys_to_virt(pa), pa, len, frames: None, exposed: AtomicBool::new(false), pin: None })
    }
    fn free(&mut self, _buf: AppleDmaBuf) {}
}
