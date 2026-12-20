//! DMA for endpoints behind an Apple Silicon DART: every buffer a driver allocates is mapped
//! into the endpoint's stream at a 16 KiB-aligned IOVA, and its bus address is that IOVA.
//!
//! Invariants:
//! - IOVAs `[0, 0x1_0000)` (null) and `[0xFFFF_C000, 0x1_0000_0000)` (the MSI doorbell page)
//!   are never handed out, so a stray null DMA faults and an MSI write never hits memory.
//! - A buffer's DART mapping (and its TLB invalidation) is gone before its physical pages go
//!   back to the allocator; when the unmap fails the pages are leaked, never reused.
//!
//! Costs: `alloc`/`free` touch one DART leaf per 16 KiB page plus one TLB invalidation;
//! [`IovaPool`] is an `O(1)` bump with an `O(F)` first-fit, coalescing free list.
#![forbid(unsafe_code)]

use alloc::sync::Arc;
use alloc::vec::Vec;
use apple_dart::{Dart, DartFault, IoProt, MmioBus, DART_PAGE_SIZE};
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem};
use makepad_os_core::hal::HalError;
use makepad_os_core::sync::TicketSpinLock;

use crate::regs::{IOVA_NULL_GUARD_END, MSI_GUARD_END, MSI_GUARD_START};

/// Abstraction over owned or `TicketSpinLock`-shared `apple_dart::Dart`.
pub trait DartDomain {
    fn va_bits(&self) -> u8;
    fn num_sids(&self) -> u16;
    fn enable_stream(&mut self, sid: u16) -> Result<(), HalError>;
    fn disable_stream(&mut self, sid: u16) -> Result<(), HalError>;
    fn map_pages(&mut self, sid: u16, iova: u64, pa: u64, len: u64, prot: IoProt) -> Result<(), HalError>;
    fn unmap_pages(&mut self, sid: u16, iova: u64, len: u64) -> Result<(), HalError>;
    fn take_fault(&self) -> Option<DartFault>;
}

impl<M: MmioBus, A: DmaAlloc, C: Clock> DartDomain for Dart<M, A, C> {
    fn va_bits(&self) -> u8 {
        self.ias_bits() as u8
    }
    fn num_sids(&self) -> u16 {
        Dart::num_sids(self)
    }
    /// Translating through the stream's tree (an existing one is kept). Each `attach_dma` makes
    /// its own `IovaPool` starting at the same IOVA, so two functions attached on one stream
    /// would collide (`AlreadyMapped`): give every attached function a distinct stream id.
    fn enable_stream(&mut self, sid: u16) -> Result<(), HalError> {
        self.enable_translation(sid)
    }
    fn disable_stream(&mut self, sid: u16) -> Result<(), HalError> {
        self.disable(sid)
    }
    fn map_pages(&mut self, sid: u16, iova: u64, pa: u64, len: u64, prot: IoProt) -> Result<(), HalError> {
        self.map_iova(sid, iova, pa, len, prot)
    }
    fn unmap_pages(&mut self, sid: u16, iova: u64, len: u64) -> Result<(), HalError> {
        self.unmap_iova(sid, iova, len)
    }
    fn take_fault(&self) -> Option<DartFault> {
        Dart::take_fault(self)
    }
}

/// Lock-guarded shared DART for multi-function endpoints (e.g., BCM4388 fn0+fn1) or shared-DART ports.
pub struct SharedDart<D: DartDomain>(Arc<TicketSpinLock<D>>);

impl<D: DartDomain> SharedDart<D> {
    pub fn new(dart: D) -> Self {
        Self(Arc::new(TicketSpinLock::new(dart)))
    }
}

impl<D: DartDomain> Clone for SharedDart<D> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<D: DartDomain> DartDomain for SharedDart<D> {
    fn va_bits(&self) -> u8 {
        self.0.lock().va_bits()
    }
    fn num_sids(&self) -> u16 {
        self.0.lock().num_sids()
    }
    fn enable_stream(&mut self, sid: u16) -> Result<(), HalError> {
        self.0.lock().enable_stream(sid)
    }
    fn disable_stream(&mut self, sid: u16) -> Result<(), HalError> {
        self.0.lock().disable_stream(sid)
    }
    fn map_pages(&mut self, sid: u16, iova: u64, pa: u64, len: u64, prot: IoProt) -> Result<(), HalError> {
        self.0.lock().map_pages(sid, iova, pa, len, prot)
    }
    fn unmap_pages(&mut self, sid: u16, iova: u64, len: u64) -> Result<(), HalError> {
        self.0.lock().unmap_pages(sid, iova, len)
    }
    fn take_fault(&self) -> Option<DartFault> {
        self.0.lock().take_fault()
    }
}

/// 16 KiB-granule IOVA allocator with free-list reuse, page-0 null guard (`0x0..0x1_0000`),
/// and MSI doorbell guard (`0xFFFF_C000..0x1_0000_0000`).
pub struct IovaPool {
    window_start: u64,
    window_end: u64,
    low_cursor: u64,
    low_end: u64,
    high_cursor: u64,
    high_end: u64,
    /// Freed ranges `(start, len)`, sorted by start, adjacent ranges merged.
    free: Vec<(u64, u64)>,
}

impl IovaPool {
    /// The IOVA space of a DART with `va_bits` address bits: the low part below the MSI guard
    /// and, past 32 bits, everything from 4 GiB up.
    pub fn new(va_bits: u8) -> Self {
        let top = 1u64.checked_shl(u32::from(va_bits)).unwrap_or(u64::MAX);
        Self::from_bounds(IOVA_NULL_GUARD_END, top)
    }

    /// Restricts allocations to whole DART pages in the firmware's byte-addressed aperture.
    pub fn with_window(base: u64, size: u64) -> Self {
        let start = base.max(IOVA_NULL_GUARD_END).checked_next_multiple_of(DART_PAGE_SIZE);
        let end = base.saturating_add(size) & !(DART_PAGE_SIZE - 1);
        Self::from_bounds(start.unwrap_or(u64::MAX), end)
    }

    fn from_bounds(start: u64, end: u64) -> Self {
        let low_end = end.min(MSI_GUARD_START);
        let high_start = start.max(MSI_GUARD_END);
        let (low_cursor, low_end) = if start < low_end { (start, low_end) } else { (0, 0) };
        let (high_cursor, high_end) = if high_start < end { (high_start, end) } else { (0, 0) };
        Self { window_start: start, window_end: end, low_cursor, low_end, high_cursor, high_end, free: Vec::new() }
    }

    /// Reserves `bytes` rounded up to 16 KiB; with `below_4g` the range ends below the MSI
    /// guard. Returns `(iova, len)`.
    pub fn alloc(&mut self, bytes: usize, below_4g: bool) -> Result<(u64, usize), HalError> {
        if bytes == 0 {
            return Err(HalError::InvalidArg);
        }
        let len = (bytes as u64).checked_next_multiple_of(DART_PAGE_SIZE).ok_or(HalError::OutOfMemory)?;
        let fits = |start: u64| !below_4g || start + len <= MSI_GUARD_START;
        if let Some(i) = self.free.iter().position(|&(s, l)| l >= len && fits(s)) {
            let (s, l) = self.free[i];
            if l == len {
                self.free.remove(i);
            } else {
                self.free[i] = (s + len, l - len);
            }
            return Ok((s, len as usize));
        }
        if !below_4g && self.high_cursor.checked_add(len).is_some_and(|e| e <= self.high_end) {
            let s = self.high_cursor;
            self.high_cursor += len;
            return Ok((s, len as usize));
        }
        if self.low_cursor.checked_add(len).is_some_and(|e| e <= self.low_end) {
            let s = self.low_cursor;
            self.low_cursor += len;
            return Ok((s, len as usize));
        }
        Err(HalError::OutOfMemory)
    }

    /// Returns a range `alloc` gave out. Ignore ranges outside the aperture or touching a guard.
    pub fn free(&mut self, iova: u64, len: usize) {
        let Some(len) = (len as u64).checked_next_multiple_of(DART_PAGE_SIZE).filter(|&l| l != 0) else { return };
        let Some(end) = iova.checked_add(len) else { return };
        if iova < self.window_start || end > self.window_end || (iova < MSI_GUARD_END && end > MSI_GUARD_START) || iova % DART_PAGE_SIZE != 0 {
            return;
        }
        let i = self.free.partition_point(|&(s, _)| s < iova);
        self.free.insert(i, (iova, len));
        if i + 1 < self.free.len() && self.free[i].0 + self.free[i].1 == self.free[i + 1].0 {
            self.free[i].1 += self.free[i + 1].1;
            self.free.remove(i + 1);
        }
        if i > 0 && self.free[i - 1].0 + self.free[i - 1].1 == self.free[i].0 {
            self.free[i - 1].1 += self.free[i].1;
            self.free.remove(i);
        }
    }

    /// The free list, for inspection: `(start, len)` sorted by start.
    pub fn free_ranges(&self) -> &[(u64, u64)] {
        &self.free
    }
}

/// A DMA buffer an endpoint reaches through the DART: `bus()` is its IOVA.
pub struct ApplePciDmaBuf<B: DmaMem> {
    inner: B,
    iova: u64,
    mapped_len: usize,
}

impl<B: DmaMem> ApplePciDmaBuf<B> {
    /// The physical address of byte 0 (what the DART maps the IOVA to).
    pub fn phys(&self) -> u64 {
        self.inner.bus()
    }
    pub fn inner(&self) -> &B {
        &self.inner
    }
}

impl<B: DmaMem> DmaMem for ApplePciDmaBuf<B> {
    fn bus(&self) -> u64 {
        self.iova
    }
    fn len(&self) -> usize {
        self.mapped_len
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        self.inner.read(off, dst)
    }
    fn write(&self, off: usize, src: &[u8]) {
        self.inner.write(off, src)
    }
    fn r32(&self, off: usize) -> u32 {
        self.inner.r32(off)
    }
    fn w32(&self, off: usize, v: u32) {
        self.inner.w32(off, v)
    }
    fn r64(&self, off: usize) -> u64 {
        self.inner.r64(off)
    }
    fn w64(&self, off: usize, v: u64) {
        self.inner.w64(off, v)
    }
}

/// The `DmaAlloc` an endpoint driver gets from `ApplePcie::attach_dma`: physical pages from
/// `phys`, mapped read/write into stream `sid` of `dart`.
pub struct ApplePciDmaAlloc<D: DartDomain, P: DmaAlloc> {
    dart: D,
    phys: P,
    sid: u16,
    pool: IovaPool,
    quarantined: bool,
}

impl<D: DartDomain, P: DmaAlloc> ApplePciDmaAlloc<D, P> {
    pub fn new(dart: D, phys: P, sid: u16, pool: IovaPool) -> Self {
        Self { dart, phys, sid, pool, quarantined: false }
    }
    pub fn sid(&self) -> u16 {
        self.sid
    }
    pub fn dart(&self) -> &D {
        &self.dart
    }
    pub fn dart_mut(&mut self) -> &mut D {
        &mut self.dart
    }
    pub fn pool(&self) -> &IovaPool {
        &self.pool
    }
    /// The pending DART fault of this allocator's DART, decoded and acknowledged.
    pub fn take_fault(&self) -> Option<DartFault> {
        self.dart.take_fault()
    }
}

impl<D: DartDomain, P: DmaAlloc> DmaAlloc for ApplePciDmaAlloc<D, P> {
    type Buf = ApplePciDmaBuf<P::Buf>;

    /// Rounds up to 16 KiB, allocates via `phys`, reserves IOVA in `pool`, maps RW in `dart`
    /// (rolling back on error) and returns a buffer whose bus address is the IOVA.
    fn alloc(&mut self, bytes: usize, below_4g: bool) -> Result<Self::Buf, HalError> {
        if self.quarantined {
            return Err(HalError::Io);
        }
        let len = bytes.max(1).checked_next_multiple_of(DART_PAGE_SIZE as usize).ok_or(HalError::OutOfMemory)?;
        let inner = self.phys.alloc(len, false)?;
        if inner.bus() % DART_PAGE_SIZE != 0 || inner.len() < len {
            self.phys.free(inner);
            return Err(HalError::UnalignedAddress);
        }
        let (iova, mapped_len) = match self.pool.alloc(len, below_4g) {
            Ok(r) => r,
            Err(e) => {
                self.phys.free(inner);
                return Err(e);
            }
        };
        if let Err(e) = self.dart.map_pages(self.sid, iova, inner.bus(), mapped_len as u64, IoProt::RW) {
            if e == HalError::Io {
                // A failed invalidation may leave a cached translation after rollback.
                self.quarantined = true;
                core::mem::forget(inner);
            } else {
                self.pool.free(iova, mapped_len);
                self.phys.free(inner);
            }
            return Err(e);
        }
        Ok(ApplePciDmaBuf { inner, iova, mapped_len })
    }

    /// Unmaps and invalidates the DART TLB first, then returns the IOVA and the pages. A failed
    /// unmap leaks both: the device might still reach the pages.
    fn free(&mut self, buf: Self::Buf) {
        if self.dart.unmap_pages(self.sid, buf.iova, buf.mapped_len as u64).is_err() {
            self.quarantined = true;
            core::mem::forget(buf);
            return;
        }
        self.pool.free(buf.iova, buf.mapped_len);
        self.phys.free(buf.inner);
    }
}
