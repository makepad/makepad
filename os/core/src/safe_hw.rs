//! Capability-scoped, 100% safe hardware-access wrappers (`#![forbid(unsafe_code)]`, `#![no_std]`).
//!
//! Every hardware driver in MakepadOS — both built-in kernel drivers and hotplugged source/USB
//! drivers — accesses hardware strictly through these bounded capability types:
//!
//! - [`MmioBar`] (alias [`BoundedMmio`]): wraps an [`Mmio`] capability with an immutable byte
//!   window `[base_off, base_off + len)`, enforcing bounds and natural alignment on every access
//!   (`r8/r16/r32/r64/w8/w16/w32/w64`) with panic-free `Result<_, MmioFault>` returns, plus
//!   monotonic capability narrowing via [`MmioBar::sub_window`] and [`MmioBar::into_sub_window`].
//! - [`DmaBuffer`] and [`DmaSlice`]: bounds- and alignment-checked safe views over a [`DmaMem`]
//!   capability (`read_checked`, `write_checked`, `r32_checked`, `w32_checked`, `r64_checked`,
//!   `w64_checked`, `bus_addr`), with monotonic narrowing via `slice` / `subslice` /
//!   `into_sub_buffer`.
//! - [`UsbDeviceCap`]: `#![no_std]` safe capability interface for hotplugged USB class drivers
//!   (`device_desc`, `speed`, `config_desc`, `control_transfer`, `bulk_in`, `bulk_out`,
//!   `interrupt_in`, `reset_endpoint`) using bounded byte slices only — zero raw pointers.
#![forbid(unsafe_code)]

use crate::drv::{DmaMem, Mmio};
use crate::hal::HalError;
use crate::usb::{decode_string_desc_ascii, DeviceDesc, EndpointDesc, SetupPacket, SsEpCompanionDesc, UsbSpeed};
use core::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollError {
    Timeout,
    BudgetExhausted,
    BusFault,
}

/// Poll until a step returns a value. An unrelated event is still a pending
/// step. The clock may wrap, and the iteration budget also bounds a stalled clock.
/// A zero timeout permits no attempts. A step must itself be bounded.
#[cfg_attr(relax, makepad::bounded_loop)]
pub fn poll_bounded<T>(
    now_ns: impl Fn() -> u64,
    timeout_ns: u64,
    max_iters: u32,
    mut step: impl FnMut() -> Result<Option<T>, PollError>,
    mut on_spin: impl FnMut(),
) -> Result<T, PollError> {
    let start = now_ns();
    for _ in 0..max_iters {
        if now_ns().wrapping_sub(start) >= timeout_ns {
            return Err(PollError::Timeout);
        }
        match step() {
            Ok(Some(value)) => return Ok(value),
            Ok(None) => on_spin(),
            Err(e) => return Err(e),
        }
    }
    Err(PollError::BudgetExhausted)
}

/// This many equal reads in a row mean that a counter stands still. Any that runs at 1 MHz or more
/// has moved long before.
pub const STALLED_READS: u32 = 10_000;

/// Spins until `counter` has moved `ticks` on from its first read; it may wrap. `false` if it stands
/// still: a stopped counter ends the wait, not the caller.
#[must_use]
pub fn wait_ticks(mut counter: impl FnMut() -> u64, ticks: u64) -> bool {
    let start = counter();
    let (mut last, mut equal) = (start, 0);
    while last.wrapping_sub(start) < ticks {
        core::hint::spin_loop();
        let now = counter();
        equal = if now == last { equal + 1 } else { 0 };
        if equal >= STALLED_READS { return false; }
        last = now;
    }
    true
}

/// Leave any excess items for the next dispatch, without popping one past the limit.
#[cfg_attr(relax, makepad::bounded_loop)]
pub fn drain_bounded<T>(max_items: usize, mut pop: impl FnMut() -> Option<T>, mut f: impl FnMut(T)) -> usize {
    for n in 0..max_items {
        let Some(item) = pop() else { return n };
        f(item);
    }
    max_items
}

// -------------------------------------------------------------------------------------------------
// Bounded MMIO capability: MmioBar<M>
// -------------------------------------------------------------------------------------------------

/// Failure returned by a checked [`MmioBar`] operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmioFault {
    /// `off + width` overflowed or exceeded the BAR window length `len`.
    OutOfBounds { off: u32, width: u32, len: u32 },
    /// `off` (or the absolute offset within a narrowed sub-window) is not naturally aligned.
    Unaligned { off: u32, align: u32 },
}

impl fmt::Display for MmioFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            MmioFault::OutOfBounds { off, width, len } => {
                write!(f, "MMIO access out of bounds: offset {off:#x} width {width} exceeds window {len:#x}")
            }
            MmioFault::Unaligned { off, align } => {
                write!(f, "MMIO access unaligned: offset {off:#x} is not {align}-byte aligned")
            }
        }
    }
}

impl MmioFault {
    pub const fn into_hal_error(self) -> HalError {
        match self {
            MmioFault::OutOfBounds { .. } => HalError::InvalidArg,
            MmioFault::Unaligned { .. } => HalError::UnalignedAddress,
        }
    }
}

/// A capability-scoped, bounds- and alignment-checked register window over an [`Mmio`] seam.
///
/// The inner `mmio` handle is private and cannot be extracted, so narrowing with
/// [`Self::sub_window`] or [`Self::into_sub_window`] strictly reduces the registers a driver
/// can reach.
#[derive(Clone, Copy)]
pub struct MmioBar<M: Mmio> {
    mmio: M,
    base_off: u32,
    len: u32,
}

impl<M: Mmio> fmt::Debug for MmioBar<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MmioBar")
            .field("base_off", &self.base_off)
            .field("len", &self.len)
            .finish()
    }
}

/// Alias for [`MmioBar`].
pub type BoundedMmio<M> = MmioBar<M>;

impl<M: Mmio> MmioBar<M> {
    /// Wraps `mmio` as a bounded window `[0, len)`.
    pub const fn new(mmio: M, len: u32) -> Self {
        Self { mmio, base_off: 0, len }
    }

    /// Length of this window in bytes.
    #[inline]
    pub const fn len(&self) -> u32 {
        self.len
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Byte offset of this window relative to the root BAR it was narrowed from.
    #[inline]
    pub const fn base_offset(&self) -> u32 {
        self.base_off
    }

    #[inline]
    fn checked_addr(&self, off: u32, width: u32) -> Result<u32, MmioFault> {
        let end = off.checked_add(width).ok_or(MmioFault::OutOfBounds { off, width, len: self.len })?;
        if end > self.len {
            return Err(MmioFault::OutOfBounds { off, width, len: self.len });
        }
        let abs = self.base_off.checked_add(off).ok_or(MmioFault::OutOfBounds { off, width, len: self.len })?;
        if abs.checked_add(width).is_none() {
            return Err(MmioFault::OutOfBounds { off, width, len: self.len });
        }
        if off % width != 0 || abs % width != 0 {
            return Err(MmioFault::Unaligned { off, align: width });
        }
        Ok(abs)
    }

    /// Borrows a narrowed capability window `[off, off + len)` inside this BAR.
    pub fn sub_window(&self, off: u32, len: u32) -> Result<MmioBar<&M>, MmioFault> {
        let end = off.checked_add(len).ok_or(MmioFault::OutOfBounds { off, width: len, len: self.len })?;
        if end > self.len {
            return Err(MmioFault::OutOfBounds { off, width: len, len: self.len });
        }
        let abs_base = self.base_off.checked_add(off).ok_or(MmioFault::OutOfBounds { off, width: len, len: self.len })?;
        if abs_base.checked_add(len).is_none() {
            return Err(MmioFault::OutOfBounds { off, width: len, len: self.len });
        }
        Ok(MmioBar { mmio: &self.mmio, base_off: abs_base, len })
    }

    /// Consumes this BAR and narrows it permanently to `[off, off + len)`.
    pub fn into_sub_window(self, off: u32, len: u32) -> Result<MmioBar<M>, MmioFault> {
        let end = off.checked_add(len).ok_or(MmioFault::OutOfBounds { off, width: len, len: self.len })?;
        if end > self.len {
            return Err(MmioFault::OutOfBounds { off, width: len, len: self.len });
        }
        let abs_base = self.base_off.checked_add(off).ok_or(MmioFault::OutOfBounds { off, width: len, len: self.len })?;
        if abs_base.checked_add(len).is_none() {
            return Err(MmioFault::OutOfBounds { off, width: len, len: self.len });
        }
        Ok(MmioBar { mmio: self.mmio, base_off: abs_base, len })
    }

    #[inline]
    pub fn r8(&self, off: u32) -> Result<u8, MmioFault> {
        Ok(self.mmio.r8(self.checked_addr(off, 1)?))
    }

    #[inline]
    pub fn r16(&self, off: u32) -> Result<u16, MmioFault> {
        Ok(self.mmio.r16(self.checked_addr(off, 2)?))
    }

    #[inline]
    pub fn r32(&self, off: u32) -> Result<u32, MmioFault> {
        Ok(self.mmio.r32(self.checked_addr(off, 4)?))
    }

    #[inline]
    pub fn r64(&self, off: u32) -> Result<u64, MmioFault> {
        Ok(self.mmio.r64(self.checked_addr(off, 8)?))
    }

    #[inline]
    pub fn w8(&self, off: u32, v: u8) -> Result<(), MmioFault> {
        self.mmio.w8(self.checked_addr(off, 1)?, v);
        Ok(())
    }

    #[inline]
    pub fn w16(&self, off: u32, v: u16) -> Result<(), MmioFault> {
        self.mmio.w16(self.checked_addr(off, 2)?, v);
        Ok(())
    }

    #[inline]
    pub fn w32(&self, off: u32, v: u32) -> Result<(), MmioFault> {
        self.mmio.w32(self.checked_addr(off, 4)?, v);
        Ok(())
    }

    #[inline]
    pub fn w64(&self, off: u32, v: u64) -> Result<(), MmioFault> {
        self.mmio.w64(self.checked_addr(off, 8)?, v);
        Ok(())
    }

    /// Reads 32-bit register `off`, clears bits in `clear`, sets bits in `set`, writes it back,
    /// and returns the new value.
    #[inline]
    pub fn modify32(&self, off: u32, clear: u32, set: u32) -> Result<u32, MmioFault> {
        let abs = self.checked_addr(off, 4)?;
        let next = (self.mmio.r32(abs) & !clear) | set;
        self.mmio.w32(abs, next);
        Ok(next)
    }
}

/// Allows passing a capability-narrowed [`MmioBar`] to any driver written against [`Mmio`].
/// Out-of-bounds or unaligned accesses trap cleanly before touching hardware.
impl<M: Mmio> Mmio for MmioBar<M> {
    fn r8(&self, off: u32) -> u8 {
        MmioBar::r8(self, off).expect("MmioBar::r8 fault")
    }
    fn r16(&self, off: u32) -> u16 {
        MmioBar::r16(self, off).expect("MmioBar::r16 fault")
    }
    fn r32(&self, off: u32) -> u32 {
        MmioBar::r32(self, off).expect("MmioBar::r32 fault")
    }
    fn r64(&self, off: u32) -> u64 {
        MmioBar::r64(self, off).expect("MmioBar::r64 fault")
    }
    fn w8(&self, off: u32, v: u8) {
        MmioBar::w8(self, off, v).expect("MmioBar::w8 fault")
    }
    fn w16(&self, off: u32, v: u16) {
        MmioBar::w16(self, off, v).expect("MmioBar::w16 fault")
    }
    fn w32(&self, off: u32, v: u32) {
        MmioBar::w32(self, off, v).expect("MmioBar::w32 fault")
    }
    fn w64(&self, off: u32, v: u64) {
        MmioBar::w64(self, off, v).expect("MmioBar::w64 fault")
    }
}

// -------------------------------------------------------------------------------------------------
// Bounded DMA capability: DmaBuffer<D> and DmaSlice<'a, D>
// -------------------------------------------------------------------------------------------------

/// Failure returned by a checked [`DmaBuffer`] or [`DmaSlice`] operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaFault {
    /// `off + access_len` overflowed or exceeded the DMA window length `len`.
    OutOfBounds { off: usize, access_len: usize, len: usize },
    /// `off` (or the absolute offset within a narrowed sub-slice) is not naturally aligned.
    Unaligned { off: usize, align: usize },
    /// Bus address calculation overflowed `u64`.
    BusOverflow,
}

impl fmt::Display for DmaFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            DmaFault::OutOfBounds { off, access_len, len } => {
                write!(f, "DMA access out of bounds: offset {off:#x} len {access_len:#x} exceeds buffer {len:#x}")
            }
            DmaFault::Unaligned { off, align } => {
                write!(f, "DMA access unaligned: offset {off:#x} is not {align}-byte aligned")
            }
            DmaFault::BusOverflow => write!(f, "DMA bus address overflow"),
        }
    }
}

impl DmaFault {
    pub const fn into_hal_error(self) -> HalError {
        match self {
            DmaFault::OutOfBounds { .. } | DmaFault::BusOverflow => HalError::InvalidArg,
            DmaFault::Unaligned { .. } => HalError::UnalignedAddress,
        }
    }
}

#[inline]
fn check_dma_range(base_off: usize, win_len: usize, off: usize, access_len: usize) -> Result<usize, DmaFault> {
    let end = off.checked_add(access_len).ok_or(DmaFault::OutOfBounds { off, access_len, len: win_len })?;
    if end > win_len {
        return Err(DmaFault::OutOfBounds { off, access_len, len: win_len });
    }
    let abs = base_off.checked_add(off).ok_or(DmaFault::OutOfBounds { off, access_len, len: win_len })?;
    if abs.checked_add(access_len).is_none() {
        return Err(DmaFault::OutOfBounds { off, access_len, len: win_len });
    }
    Ok(abs)
}

#[inline]
fn check_dma_aligned(base_off: usize, win_len: usize, off: usize, width: usize) -> Result<usize, DmaFault> {
    let abs = check_dma_range(base_off, win_len, off, width)?;
    if off % width != 0 || abs % width != 0 {
        return Err(DmaFault::Unaligned { off, align: width });
    }
    Ok(abs)
}

#[inline]
fn check_dma_bus(bus_base: u64, base_off: usize, win_len: usize, off: usize, access_len: usize) -> Result<u64, DmaFault> {
    let abs = check_dma_range(base_off, win_len, off, access_len)?;
    let abs_u64 = u64::try_from(abs).map_err(|_| DmaFault::BusOverflow)?;
    let len_u64 = u64::try_from(access_len).map_err(|_| DmaFault::BusOverflow)?;
    let addr = bus_base.checked_add(abs_u64).ok_or(DmaFault::BusOverflow)?;
    if addr.checked_add(len_u64).is_none() {
        return Err(DmaFault::BusOverflow);
    }
    Ok(addr)
}

/// An owned, bounds- and alignment-checked view over a [`DmaMem`] capability.
#[derive(Clone)]
pub struct DmaBuffer<D: DmaMem> {
    dma: D,
    base_off: usize,
    len: usize,
}

impl<D: DmaMem> fmt::Debug for DmaBuffer<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DmaBuffer")
            .field("base_off", &self.base_off)
            .field("len", &self.len)
            .finish()
    }
}

impl<D: DmaMem> DmaBuffer<D> {
    /// Wraps `dma` as a bounded buffer covering `[0, dma.len())`.
    pub fn new(dma: D) -> Self {
        let len = dma.len();
        Self { dma, base_off: 0, len }
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Borrows the full buffer as a [`DmaSlice`].
    #[inline]
    pub fn as_slice(&self) -> DmaSlice<'_, D> {
        DmaSlice { dma: &self.dma, base_off: self.base_off, len: self.len }
    }

    /// Borrows a narrowed [`DmaSlice`] covering `[off, off + len)`.
    pub fn slice(&self, off: usize, len: usize) -> Result<DmaSlice<'_, D>, DmaFault> {
        self.as_slice().subslice(off, len)
    }

    /// Consumes this buffer and narrows its capability permanently to `[off, off + len)`.
    pub fn into_sub_buffer(self, off: usize, len: usize) -> Result<DmaBuffer<D>, DmaFault> {
        let abs = check_dma_range(self.base_off, self.len, off, len)?;
        Ok(DmaBuffer { dma: self.dma, base_off: abs, len })
    }

    /// Returns the device-visible bus address for `[off, off + len)`, failing if out of bounds
    /// or if bus arithmetic overflows `u64`.
    #[inline]
    pub fn bus_addr(&self, off: usize, len: usize) -> Result<u64, DmaFault> {
        check_dma_bus(self.dma.bus(), self.base_off, self.len, off, len)
    }

    #[inline]
    pub fn read_checked(&self, off: usize, dst: &mut [u8]) -> Result<(), DmaFault> {
        let abs = check_dma_range(self.base_off, self.len, off, dst.len())?;
        if !dst.is_empty() {
            self.dma.read(abs, dst);
        }
        Ok(())
    }

    #[inline]
    pub fn write_checked(&self, off: usize, src: &[u8]) -> Result<(), DmaFault> {
        let abs = check_dma_range(self.base_off, self.len, off, src.len())?;
        if !src.is_empty() {
            self.dma.write(abs, src);
        }
        Ok(())
    }

    #[inline]
    pub fn r32_checked(&self, off: usize) -> Result<u32, DmaFault> {
        let abs = check_dma_aligned(self.base_off, self.len, off, 4)?;
        Ok(self.dma.r32(abs))
    }

    #[inline]
    pub fn w32_checked(&self, off: usize, v: u32) -> Result<(), DmaFault> {
        let abs = check_dma_aligned(self.base_off, self.len, off, 4)?;
        self.dma.w32(abs, v);
        Ok(())
    }

    #[inline]
    pub fn r64_checked(&self, off: usize) -> Result<u64, DmaFault> {
        let abs = check_dma_aligned(self.base_off, self.len, off, 8)?;
        Ok(self.dma.r64(abs))
    }

    #[inline]
    pub fn w64_checked(&self, off: usize, v: u64) -> Result<(), DmaFault> {
        let abs = check_dma_aligned(self.base_off, self.len, off, 8)?;
        self.dma.w64(abs, v);
        Ok(())
    }
}

/// A borrowed, bounds- and alignment-checked view over a [`DmaMem`] capability.
pub struct DmaSlice<'a, D: DmaMem + ?Sized> {
    dma: &'a D,
    base_off: usize,
    len: usize,
}

impl<D: DmaMem + ?Sized> Copy for DmaSlice<'_, D> {}
impl<D: DmaMem + ?Sized> Clone for DmaSlice<'_, D> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<D: DmaMem + ?Sized> fmt::Debug for DmaSlice<'_, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DmaSlice")
            .field("base_off", &self.base_off)
            .field("len", &self.len)
            .finish()
    }
}

impl<'a, D: DmaMem + ?Sized> DmaSlice<'a, D> {
    /// Creates a bounded slice covering the entirety of `dma`.
    pub fn new(dma: &'a D) -> Self {
        Self { dma, base_off: 0, len: dma.len() }
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Narrows this slice to `[off, off + len)`.
    pub fn subslice(&self, off: usize, len: usize) -> Result<DmaSlice<'a, D>, DmaFault> {
        let abs = check_dma_range(self.base_off, self.len, off, len)?;
        Ok(DmaSlice { dma: self.dma, base_off: abs, len })
    }

    /// Returns the device-visible bus address for `[off, off + len)`.
    #[inline]
    pub fn bus_addr(&self, off: usize, len: usize) -> Result<u64, DmaFault> {
        check_dma_bus(self.dma.bus(), self.base_off, self.len, off, len)
    }

    #[inline]
    pub fn read_checked(&self, off: usize, dst: &mut [u8]) -> Result<(), DmaFault> {
        let abs = check_dma_range(self.base_off, self.len, off, dst.len())?;
        if !dst.is_empty() {
            self.dma.read(abs, dst);
        }
        Ok(())
    }

    #[inline]
    pub fn write_checked(&self, off: usize, src: &[u8]) -> Result<(), DmaFault> {
        let abs = check_dma_range(self.base_off, self.len, off, src.len())?;
        if !src.is_empty() {
            self.dma.write(abs, src);
        }
        Ok(())
    }

    #[inline]
    pub fn r32_checked(&self, off: usize) -> Result<u32, DmaFault> {
        let abs = check_dma_aligned(self.base_off, self.len, off, 4)?;
        Ok(self.dma.r32(abs))
    }

    #[inline]
    pub fn w32_checked(&self, off: usize, v: u32) -> Result<(), DmaFault> {
        let abs = check_dma_aligned(self.base_off, self.len, off, 4)?;
        self.dma.w32(abs, v);
        Ok(())
    }

    #[inline]
    pub fn r64_checked(&self, off: usize) -> Result<u64, DmaFault> {
        let abs = check_dma_aligned(self.base_off, self.len, off, 8)?;
        Ok(self.dma.r64(abs))
    }

    #[inline]
    pub fn w64_checked(&self, off: usize, v: u64) -> Result<(), DmaFault> {
        let abs = check_dma_aligned(self.base_off, self.len, off, 8)?;
        self.dma.w64(abs, v);
        Ok(())
    }
}

impl<D: DmaMem> DmaMem for DmaBuffer<D> {
    fn bus(&self) -> u64 {
        self.bus_addr(0, self.len).expect("DmaBuffer::bus overflow")
    }
    fn len(&self) -> usize {
        self.len
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        self.read_checked(off, dst).expect("DmaBuffer::read fault")
    }
    fn write(&self, off: usize, src: &[u8]) {
        self.write_checked(off, src).expect("DmaBuffer::write fault")
    }
    fn r32(&self, off: usize) -> u32 {
        let abs = check_dma_range(self.base_off, self.len, off, 4).expect("DmaBuffer::r32 fault");
        self.dma.r32(abs)
    }
    fn w32(&self, off: usize, v: u32) {
        let abs = check_dma_range(self.base_off, self.len, off, 4).expect("DmaBuffer::w32 fault");
        self.dma.w32(abs, v)
    }
    fn r64(&self, off: usize) -> u64 {
        let abs = check_dma_range(self.base_off, self.len, off, 8).expect("DmaBuffer::r64 fault");
        self.dma.r64(abs)
    }
    fn w64(&self, off: usize, v: u64) {
        let abs = check_dma_range(self.base_off, self.len, off, 8).expect("DmaBuffer::w64 fault");
        self.dma.w64(abs, v)
    }
}

impl<D: DmaMem + ?Sized> DmaMem for DmaSlice<'_, D> {
    fn bus(&self) -> u64 {
        self.bus_addr(0, self.len).expect("DmaSlice::bus overflow")
    }
    fn len(&self) -> usize {
        self.len
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        self.read_checked(off, dst).expect("DmaSlice::read fault")
    }
    fn write(&self, off: usize, src: &[u8]) {
        self.write_checked(off, src).expect("DmaSlice::write fault")
    }
    fn r32(&self, off: usize) -> u32 {
        let abs = check_dma_range(self.base_off, self.len, off, 4).expect("DmaSlice::r32 fault");
        self.dma.r32(abs)
    }
    fn w32(&self, off: usize, v: u32) {
        let abs = check_dma_range(self.base_off, self.len, off, 4).expect("DmaSlice::w32 fault");
        self.dma.w32(abs, v)
    }
    fn r64(&self, off: usize) -> u64 {
        let abs = check_dma_range(self.base_off, self.len, off, 8).expect("DmaSlice::r64 fault");
        self.dma.r64(abs)
    }
    fn w64(&self, off: usize, v: u64) {
        let abs = check_dma_range(self.base_off, self.len, off, 8).expect("DmaSlice::w64 fault");
        self.dma.w64(abs, v)
    }
}

// -------------------------------------------------------------------------------------------------
// Safe USB device capability: UsbDeviceCap
// -------------------------------------------------------------------------------------------------

/// Failure returned by a [`UsbDeviceCap`] transfer or endpoint operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbError {
    /// Endpoint returned a STALL handshake (clear via [`UsbDeviceCap::reset_endpoint`]).
    Stall,
    /// Transfer did not complete within `timeout_ms`.
    Timeout,
    /// The device was disconnected or reset.
    Disconnected,
    /// Endpoint address, direction, request, or buffer length is invalid.
    InvalidArg,
    /// The capability does not grant access to this endpoint or request.
    PermissionDenied,
    /// Device sent more bytes than the caller's slice can hold (babble / overrun).
    Overflow,
    /// Host-controller or bus transaction error.
    Io,
}

impl fmt::Display for UsbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UsbError::Stall => write!(f, "USB endpoint stalled"),
            UsbError::Timeout => write!(f, "USB transfer timed out"),
            UsbError::Disconnected => write!(f, "USB device disconnected"),
            UsbError::InvalidArg => write!(f, "invalid USB transfer argument"),
            UsbError::PermissionDenied => write!(f, "USB capability refused operation"),
            UsbError::Overflow => write!(f, "USB transfer overflow/babble"),
            UsbError::Io => write!(f, "USB bus I/O error"),
        }
    }
}

impl UsbError {
    pub const fn into_hal_error(self) -> HalError {
        match self {
            UsbError::InvalidArg => HalError::InvalidArg,
            UsbError::PermissionDenied => HalError::Unsupported,
            UsbError::Disconnected => HalError::NotFound,
            UsbError::Stall | UsbError::Timeout | UsbError::Overflow | UsbError::Io => HalError::Io,
        }
    }
}

/// Opaque identifier for an active isochronous stream opened via [`UsbDeviceCap::open_isoch_stream`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IsochStreamId(pub u16);

/// Configuration for an isochronous endpoint stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IsochStreamConfig {
    /// Base `wMaxPacketSize & 0x7FF`.
    pub max_packet: u16,
    /// SuperSpeed `bMaxBurst` or High-Speed additional transactions per microframe (`0..=15`).
    pub max_burst: u8,
    /// SuperSpeed Isoch `Mult` (`0..=2`); MUST be `0` on USB 2.0.
    pub mult: u8,
    /// Max ESIT Payload in bytes (`0` => compute from `max_packet` / `max_burst` / `mult`).
    pub bytes_per_interval: u16,
    /// Raw `bInterval` from `EndpointDesc`.
    pub interval: u8,
    /// Packets in circular DMA slab (power of 2, `8..=64`).
    pub ring_packets: u8,
    /// `true` for Isoch IN, `false` for Isoch OUT.
    pub dir_in: bool,
}

/// Completion status of an isochronous packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsochStatus {
    Ok,
    ShortPacket,
    MissedService,
    Underrun,
    Overrun,
    BusError(u8),
}

/// Metadata returned with each completed isochronous packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IsochPacketMeta {
    pub len: u16,
    pub mfindex: u16,
    pub status: IsochStatus,
}

/// Capability-scoped, `#![no_std]` safe USB device interface for hotplugged USB class drivers.
///
/// A driver holding a `UsbDeviceCap` talks exclusively to its single bound USB device through
/// bounded Rust slices — zero raw pointers, zero DMA addresses, zero direct xHCI access.
pub trait UsbDeviceCap {
    /// Parsed 18-byte USB device descriptor (VID/PID, class, ep0 max packet, configuration count).
    fn device_desc(&self) -> DeviceDesc;

    /// Negotiated link speed of this device.
    fn speed(&self) -> UsbSpeed;

    /// Raw bytes of the active configuration descriptor (walkable with [`crate::usb::walk_config`]
    /// or [`crate::usb::summarize_config`]).
    fn config_desc(&self) -> &[u8];

    /// Executes a synchronous control transfer on endpoint 0.
    ///
    /// - When `setup.device_to_host()` is `true` (IN), up to `data.len()` bytes are read into
    ///   `data` and the actual byte count received is returned.
    /// - When `setup.device_to_host()` is `false` (OUT), `data` is transmitted and the byte count
    ///   sent is returned.
    /// - Implementations verify `usize::from(setup.length) == data.len()` (else
    ///   [`UsbError::InvalidArg`]).
    fn control_transfer(&mut self, setup: SetupPacket, data: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError>;

    /// Reads up to `buf.len()` bytes from bulk IN endpoint `ep` (bit 7 set, e.g. `0x81`).
    fn bulk_in(&mut self, ep: u8, buf: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError>;

    /// Writes `data` to bulk OUT endpoint `ep` (bit 7 clear, e.g. `0x02`).
    fn bulk_out(&mut self, ep: u8, data: &[u8], timeout_ms: u32) -> Result<usize, UsbError>;

    /// Reads up to `buf.len()` bytes from interrupt IN endpoint `ep` (bit 7 set, e.g. `0x81`).
    fn interrupt_in(&mut self, ep: u8, buf: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError>;

    /// Keeps one maximum-size interrupt or bulk IN packet armed across polls. Returns
    /// `None` while waiting and `Some(0)` for a completed zero-length packet.
    /// The caller supplies room for a full packet and uses this method exclusively
    /// on the endpoint until reset or reconfiguration. No caller buffer is retained.
    fn poll_interrupt_in(&mut self, _ep: u8, _buf: &mut [u8]) -> Result<Option<usize>, UsbError> {
        Err(UsbError::PermissionDenied)
    }

    /// Sends one packet on an interrupt or bulk OUT endpoint without waiting for it. Returns
    /// `None` until the device took it: the caller repeats the call with the same packet, and
    /// uses this method exclusively on the endpoint until reset or reconfiguration.
    fn poll_out(&mut self, _ep: u8, _data: &[u8]) -> Result<Option<usize>, UsbError> {
        Err(UsbError::PermissionDenied)
    }

    /// Takes every endpoint but the control one out of the host controller, the boot keyboards
    /// and mice its driver serves itself included: what they hold down is released. The device
    /// is not told; `configure_endpoints` sets endpoints up again.
    fn drop_endpoints(&mut self) -> Result<(), UsbError> {
        Err(UsbError::PermissionDenied)
    }

    /// Clears a HALT/STALL condition and resets the data toggle on endpoint `ep`.
    fn reset_endpoint(&mut self, ep: u8) -> Result<(), UsbError>;

    // --- class-compliant extensions (backward-compatible defaults) ---

    /// Switches `interface` to alternate setting `alt` and reconfigures its endpoints in the HC.
    fn set_interface(&mut self, _interface: u8, _alt: u8) -> Result<(), UsbError> {
        Err(UsbError::PermissionDenied)
    }

    /// Writes `data` to interrupt OUT endpoint `ep` (bit 7 clear).
    fn interrupt_out(&mut self, _ep: u8, _data: &[u8], _timeout_ms: u32) -> Result<usize, UsbError> {
        Err(UsbError::PermissionDenied)
    }

    /// Opens and primes an isochronous IN or OUT streaming ring on endpoint `ep`.
    fn open_isoch_stream(&mut self, _ep: u8, _cfg: IsochStreamConfig) -> Result<IsochStreamId, UsbError> {
        Err(UsbError::PermissionDenied)
    }

    /// Stops and tears down an active isochronous stream.
    fn close_isoch_stream(&mut self, _stream: IsochStreamId) -> Result<(), UsbError> {
        Err(UsbError::PermissionDenied)
    }

    /// Polls the next completed isochronous IN packet into `dst`.
    fn isoch_poll_in(&mut self, _stream: IsochStreamId, _dst: &mut [u8]) -> Result<IsochPacketMeta, UsbError> {
        Err(UsbError::PermissionDenied)
    }

    /// Submits one isochronous OUT packet (`frame_id: None` schedules ASAP via SIA).
    fn isoch_submit_out(&mut self, _stream: IsochStreamId, _src: &[u8], _frame_id: Option<u16>) -> Result<(), UsbError> {
        Err(UsbError::PermissionDenied)
    }

    /// Configures endpoints for the currently active alternate setting (called automatically by
    /// `set_interface`, or directly for Alt 0 endpoints on attach).
    fn configure_endpoints(&mut self, _eps: &[(EndpointDesc, Option<SsEpCompanionDesc>)]) -> Result<(), UsbError> {
        Err(UsbError::PermissionDenied)
    }

    /// Reads string descriptor `index` (English US LANGID `0x0409`) and decodes UTF-16LE to ASCII.
    fn get_string_ascii(&mut self, index: u8, out: &mut [u8]) -> Result<usize, UsbError> {
        if index == 0 {
            return Err(UsbError::InvalidArg);
        }
        let mut raw = [0u8; 255];
        let got = self.control_transfer(SetupPacket::get_string_descriptor(index, 0x0409, raw.len() as u16), &mut raw, 1000)?;
        decode_string_desc_ascii(&raw[..got], out).ok_or(UsbError::Io)
    }

    /// Current 14-bit xHCI microframe index (`MFINDEX`, 125 us ticks).
    fn mfindex(&self) -> u16 {
        0
    }

    /// `true` while the bound USB device is still attached and reachable.
    fn is_connected(&self) -> bool {
        true
    }
}

impl<T: UsbDeviceCap + ?Sized> UsbDeviceCap for &mut T {
    fn device_desc(&self) -> DeviceDesc {
        (**self).device_desc()
    }
    fn speed(&self) -> UsbSpeed {
        (**self).speed()
    }
    fn config_desc(&self) -> &[u8] {
        (**self).config_desc()
    }
    fn control_transfer(&mut self, setup: SetupPacket, data: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError> {
        (**self).control_transfer(setup, data, timeout_ms)
    }
    fn bulk_in(&mut self, ep: u8, buf: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError> {
        (**self).bulk_in(ep, buf, timeout_ms)
    }
    fn bulk_out(&mut self, ep: u8, data: &[u8], timeout_ms: u32) -> Result<usize, UsbError> {
        (**self).bulk_out(ep, data, timeout_ms)
    }
    fn interrupt_in(&mut self, ep: u8, buf: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError> {
        (**self).interrupt_in(ep, buf, timeout_ms)
    }
    fn poll_interrupt_in(&mut self, ep: u8, buf: &mut [u8]) -> Result<Option<usize>, UsbError> {
        (**self).poll_interrupt_in(ep, buf)
    }
    fn poll_out(&mut self, ep: u8, data: &[u8]) -> Result<Option<usize>, UsbError> {
        (**self).poll_out(ep, data)
    }
    fn drop_endpoints(&mut self) -> Result<(), UsbError> {
        (**self).drop_endpoints()
    }
    fn reset_endpoint(&mut self, ep: u8) -> Result<(), UsbError> {
        (**self).reset_endpoint(ep)
    }
    fn set_interface(&mut self, interface: u8, alt: u8) -> Result<(), UsbError> {
        (**self).set_interface(interface, alt)
    }
    fn interrupt_out(&mut self, ep: u8, data: &[u8], timeout_ms: u32) -> Result<usize, UsbError> {
        (**self).interrupt_out(ep, data, timeout_ms)
    }
    fn open_isoch_stream(&mut self, ep: u8, cfg: IsochStreamConfig) -> Result<IsochStreamId, UsbError> {
        (**self).open_isoch_stream(ep, cfg)
    }
    fn close_isoch_stream(&mut self, stream: IsochStreamId) -> Result<(), UsbError> {
        (**self).close_isoch_stream(stream)
    }
    fn isoch_poll_in(&mut self, stream: IsochStreamId, dst: &mut [u8]) -> Result<IsochPacketMeta, UsbError> {
        (**self).isoch_poll_in(stream, dst)
    }
    fn isoch_submit_out(&mut self, stream: IsochStreamId, src: &[u8], frame_id: Option<u16>) -> Result<(), UsbError> {
        (**self).isoch_submit_out(stream, src, frame_id)
    }
    fn configure_endpoints(&mut self, eps: &[(EndpointDesc, Option<SsEpCompanionDesc>)]) -> Result<(), UsbError> {
        (**self).configure_endpoints(eps)
    }
    fn get_string_ascii(&mut self, index: u8, out: &mut [u8]) -> Result<usize, UsbError> {
        (**self).get_string_ascii(index, out)
    }
    fn mfindex(&self) -> u16 {
        (**self).mfindex()
    }
    fn is_connected(&self) -> bool {
        (**self).is_connected()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usb::{summarize_config, KbdState, HID_PROTOCOL_KEYBOARD};
    use crate::virtio::{VirtioInputEvent, EV_KEY, EV_SYN};
    use alloc::vec;
    use alloc::vec::Vec;
    use core::cell::{Cell, RefCell};

    #[test]
    fn poll_bounded_monotonic_rejects_deadline_reset() {
        let now = Cell::new(u64::MAX - 2);
        let mut events = 0;
        let result = poll_bounded(|| now.get(), 5, 100, || {
            events += 1;
            Ok((events == 6).then_some(()))
        }, || now.set(now.get().wrapping_add(1)));
        assert_eq!(result, Err(PollError::Timeout));
        assert_eq!(events, 5);
    }

    #[test]
    fn a_wait_ends_on_a_counter_that_stands_still() {
        // Ticks once every `slow` reads, over the wrap, and stops for good after `last` ticks.
        let wait = |slow: u64, last: u64, ticks| {
            let mut reads = 0;
            let done = wait_ticks(|| { reads += 1; (u64::MAX - 2).wrapping_add((reads / slow).min(last)) }, ticks);
            (done, reads)
        };
        let limit = u64::from(STALLED_READS);
        assert_eq!(wait(1, u64::MAX, 10), (true, 11));
        assert!(wait(limit - 1, u64::MAX, 10).0, "slow, but it moves");
        assert_eq!(wait(1, 0, 10), (false, limit + 1));
        let (done, reads) = wait(1, 5, 10);
        assert!(!done && reads <= limit + 10, "stopped halfway: {reads}");
        assert_eq!(wait(1, 0, 0), (true, 1), "nothing to wait for");
    }

    #[test]
    fn poll_bounded_stalled_clock_and_terminal_steps() {
        let mut spins = 0;
        assert_eq!(poll_bounded(|| 1, 5, 3, || Ok(None::<()>), || spins += 1), Err(PollError::BudgetExhausted));
        assert_eq!(spins, 3);
        assert_eq!(poll_bounded(|| 1, 5, 1, || Ok(Some(7)), || panic!()), Ok(7));
        assert_eq!(poll_bounded::<()>(|| 1, 5, 1, || Err(PollError::BusFault), || panic!()), Err(PollError::BusFault));
        assert_eq!(poll_bounded::<()>(|| 1, 0, 1, || panic!(), || panic!()), Err(PollError::Timeout));
        assert_eq!(poll_bounded::<()>(|| 1, 5, 0, || panic!(), || panic!()), Err(PollError::BudgetExhausted));
    }

    #[test]
    fn drain_bounded_leaves_next_item_queued() {
        let mut input = 1..=4;
        let mut sum = 0;
        assert_eq!(drain_bounded(0, || input.next(), |_| panic!()), 0);
        assert_eq!(drain_bounded(2, || input.next(), |n| sum += n), 2);
        assert_eq!(sum, 3);
        assert_eq!(drain_bounded(8, || input.next(), |n| sum += n), 2);
        assert_eq!(sum, 10);
    }

    /// Byte-addressable mock register bank for `MmioBar` tests.
    struct ByteRegs {
        mem: RefCell<Vec<u8>>,
    }

    impl ByteRegs {
        fn new(len: usize) -> Self {
            Self { mem: RefCell::new(vec![0u8; len]) }
        }
    }

    impl Mmio for ByteRegs {
        fn r8(&self, off: u32) -> u8 {
            self.mem.borrow()[off as usize]
        }
        fn r16(&self, off: u32) -> u16 {
            let m = self.mem.borrow();
            let i = off as usize;
            u16::from_le_bytes([m[i], m[i + 1]])
        }
        fn r32(&self, off: u32) -> u32 {
            let m = self.mem.borrow();
            let i = off as usize;
            u32::from_le_bytes([m[i], m[i + 1], m[i + 2], m[i + 3]])
        }
        fn w8(&self, off: u32, v: u8) {
            self.mem.borrow_mut()[off as usize] = v;
        }
        fn w16(&self, off: u32, v: u16) {
            let i = off as usize;
            self.mem.borrow_mut()[i..i + 2].copy_from_slice(&v.to_le_bytes());
        }
        fn w32(&self, off: u32, v: u32) {
            let i = off as usize;
            self.mem.borrow_mut()[i..i + 4].copy_from_slice(&v.to_le_bytes());
        }
    }

    struct MockDmaBuf {
        bus: u64,
        mem: RefCell<Vec<u8>>,
    }

    impl MockDmaBuf {
        fn new(bus: u64, len: usize) -> Self {
            Self { bus, mem: RefCell::new(vec![0u8; len]) }
        }
    }

    impl DmaMem for MockDmaBuf {
        fn bus(&self) -> u64 {
            self.bus
        }
        fn len(&self) -> usize {
            self.mem.borrow().len()
        }
        fn read(&self, off: usize, dst: &mut [u8]) {
            dst.copy_from_slice(&self.mem.borrow()[off..off + dst.len()]);
        }
        fn write(&self, off: usize, src: &[u8]) {
            self.mem.borrow_mut()[off..off + src.len()].copy_from_slice(src);
        }
        fn r32(&self, off: usize) -> u32 {
            let mut b = [0u8; 4];
            self.read(off, &mut b);
            u32::from_le_bytes(b)
        }
        fn w32(&self, off: usize, v: u32) {
            self.write(off, &v.to_le_bytes());
        }
        fn r64(&self, off: usize) -> u64 {
            let mut b = [0u8; 8];
            self.read(off, &mut b);
            u64::from_le_bytes(b)
        }
        fn w64(&self, off: usize, v: u64) {
            self.write(off, &v.to_le_bytes());
        }
    }

    #[test]
    fn mmio_bar_bounds_alignment_and_sub_window() {
        let bar = MmioBar::new(ByteRegs::new(0x40), 0x40);
        assert_eq!((bar.len(), bar.is_empty(), bar.base_offset()), (0x40, false, 0));

        // Valid aligned accesses of every width.
        bar.w8(0x01, 0xAB).unwrap();
        assert_eq!(bar.r8(0x01), Ok(0xAB));
        bar.w16(0x02, 0xCDEF).unwrap();
        assert_eq!(bar.r16(0x02), Ok(0xCDEF));
        bar.w32(0x04, 0x1122_3344).unwrap();
        assert_eq!(bar.r32(0x04), Ok(0x1122_3344));
        assert_eq!(bar.modify32(0x04, 0x00FF_0000, 0x00AA_0000), Ok(0x11AA_3344));
        assert_eq!(bar.r32(0x04), Ok(0x11AA_3344));
        bar.w64(0x08, 0x0123_4567_89AB_CDEF).unwrap();
        assert_eq!(bar.r64(0x08), Ok(0x0123_4567_89AB_CDEF));

        // Out-of-bounds and u32 overflow are rejected cleanly without panic or UB.
        assert_eq!(bar.r8(0x40), Err(MmioFault::OutOfBounds { off: 0x40, width: 1, len: 0x40 }));
        assert_eq!(bar.w16(0x3F, 1), Err(MmioFault::OutOfBounds { off: 0x3F, width: 2, len: 0x40 }));
        assert_eq!(bar.r32(0x3E), Err(MmioFault::OutOfBounds { off: 0x3E, width: 4, len: 0x40 }));
        assert_eq!(bar.w64(0x3C, 1), Err(MmioFault::OutOfBounds { off: 0x3C, width: 8, len: 0x40 }));
        assert_eq!(bar.r32(u32::MAX - 1), Err(MmioFault::OutOfBounds { off: u32::MAX - 1, width: 4, len: 0x40 }));

        // Misaligned accesses are rejected cleanly.
        assert_eq!(bar.r16(0x01), Err(MmioFault::Unaligned { off: 0x01, align: 2 }));
        assert_eq!(bar.w16(0x03, 0), Err(MmioFault::Unaligned { off: 0x03, align: 2 }));
        assert_eq!(bar.r32(0x02), Err(MmioFault::Unaligned { off: 0x02, align: 4 }));
        assert_eq!(bar.w32(0x06, 0), Err(MmioFault::Unaligned { off: 0x06, align: 4 }));
        assert_eq!(bar.r64(0x04), Err(MmioFault::Unaligned { off: 0x04, align: 8 }));
        assert_eq!(bar.w64(0x0C, 0), Err(MmioFault::Unaligned { off: 0x0C, align: 8 }));

        // Capability narrowing via sub_window.
        let sub = bar.sub_window(0x20, 0x10).unwrap();
        assert_eq!((sub.base_offset(), sub.len()), (0x20, 0x10));
        sub.w32(0x00, 0xDEAD_BEEF).unwrap();
        assert_eq!(bar.r32(0x20), Ok(0xDEAD_BEEF), "sub-window offset 0 hits parent offset 0x20");
        assert_eq!(sub.r32(0x10), Err(MmioFault::OutOfBounds { off: 0x10, width: 4, len: 0x10 }));
        // Cannot widen or escape parent window.
        assert_eq!(sub.sub_window(0x08, 0x10).unwrap_err(), MmioFault::OutOfBounds { off: 0x08, width: 0x10, len: 0x10 });
        assert_eq!(bar.sub_window(0x38, 0x10).unwrap_err(), MmioFault::OutOfBounds { off: 0x38, width: 0x10, len: 0x40 });

        // Unaligned sub-window base rejects 32-bit access even at relative offset 0.
        let unaligned_sub = bar.sub_window(0x22, 0x08).unwrap();
        assert_eq!(unaligned_sub.r16(0x00), Ok(0xDEAD));
        assert_eq!(unaligned_sub.r32(0x00), Err(MmioFault::Unaligned { off: 0x00, align: 4 }));

        // Works transparently through the `Mmio` trait when handed to existing drivers.
        fn read_word_via_trait(m: &impl Mmio, off: u32) -> u32 {
            m.r32(off)
        }
        assert_eq!(read_word_via_trait(&sub, 0), 0xDEAD_BEEF);

        // Owned narrowing (`into_sub_window`) works identically.
        let owned_sub = bar.into_sub_window(0x20, 0x10).unwrap();
        assert_eq!(owned_sub.r32(0), Ok(0xDEAD_BEEF));
        assert_eq!(owned_sub.r32(0x10), Err(MmioFault::OutOfBounds { off: 0x10, width: 4, len: 0x10 }));
    }

    #[test]
    fn dma_buffer_and_slice_checked_access_and_bus_addr() {
        let buf = DmaBuffer::new(MockDmaBuf::new(0x1000_0000, 64));
        assert_eq!((buf.len(), buf.is_empty()), (64, false));

        // Checked byte and word access.
        buf.write_checked(0, b"makepados").unwrap();
        let mut out = [0u8; 9];
        buf.read_checked(0, &mut out).unwrap();
        assert_eq!(&out, b"makepados");

        buf.w32_checked(16, 0xAABB_CCDD).unwrap();
        assert_eq!(buf.r32_checked(16), Ok(0xAABB_CCDD));
        buf.w64_checked(24, 0x0102_0304_0506_0708).unwrap();
        assert_eq!(buf.r64_checked(24), Ok(0x0102_0304_0506_0708));
        assert_eq!(buf.bus_addr(24, 8), Ok(0x1000_0018));
        assert_eq!(buf.bus_addr(64, 0), Ok(0x1000_0040));

        // Out-of-bounds, overflow, and misaligned accesses are rejected cleanly.
        assert_eq!(buf.read_checked(60, &mut [0u8; 8]), Err(DmaFault::OutOfBounds { off: 60, access_len: 8, len: 64 }));
        assert_eq!(buf.write_checked(usize::MAX, &[1]), Err(DmaFault::OutOfBounds { off: usize::MAX, access_len: 1, len: 64 }));
        assert_eq!(buf.r32_checked(62), Err(DmaFault::OutOfBounds { off: 62, access_len: 4, len: 64 }));
        assert_eq!(buf.r32_checked(2), Err(DmaFault::Unaligned { off: 2, align: 4 }));
        assert_eq!(buf.w32_checked(6, 1), Err(DmaFault::Unaligned { off: 6, align: 4 }));
        assert_eq!(buf.r64_checked(4), Err(DmaFault::Unaligned { off: 4, align: 8 }));
        assert_eq!(buf.w64_checked(12, 1), Err(DmaFault::Unaligned { off: 12, align: 8 }));
        assert_eq!(buf.bus_addr(60, 8), Err(DmaFault::OutOfBounds { off: 60, access_len: 8, len: 64 }));

        // Narrowed DmaSlice enforces relative window and relative bus addresses.
        let slice = buf.slice(16, 24).unwrap();
        assert_eq!(slice.r32_checked(0), Ok(0xAABB_CCDD));
        assert_eq!(slice.r64_checked(8), Ok(0x0102_0304_0506_0708));
        assert_eq!(slice.bus_addr(8, 8), Ok(0x1000_0018));
        assert_eq!(slice.r64_checked(20), Err(DmaFault::OutOfBounds { off: 20, access_len: 8, len: 24 }));
        assert_eq!(slice.subslice(16, 16).err(), Some(DmaFault::OutOfBounds { off: 16, access_len: 16, len: 24 }));

        // Unaligned subslice rejects aligned 32-bit access at offset 0 because absolute offset is unaligned.
        let odd_slice = buf.slice(18, 8).unwrap();
        assert_eq!(odd_slice.r32_checked(0), Err(DmaFault::Unaligned { off: 0, align: 4 }));

        // Bus address overflow is caught cleanly.
        let high = DmaBuffer::new(MockDmaBuf::new(u64::MAX - 4, 16));
        assert_eq!(high.bus_addr(0, 8), Err(DmaFault::BusOverflow));
        assert_eq!(high.bus_addr(8, 4), Err(DmaFault::BusOverflow));

        // Owned narrowing (`into_sub_buffer`).
        let sub = buf.into_sub_buffer(24, 16).unwrap();
        assert_eq!(sub.r64_checked(0), Ok(0x0102_0304_0506_0708));
        assert_eq!(sub.bus_addr(0, 8), Ok(0x1000_0018));
        assert_eq!(sub.r64_checked(16), Err(DmaFault::OutOfBounds { off: 16, access_len: 8, len: 16 }));
    }

    /// Mock USB device backing a safe HID boot keyboard + CDC bulk loopback driver probe.
    struct MockUsbDevice {
        desc: DeviceDesc,
        speed: UsbSpeed,
        config: Vec<u8>,
        allowed_eps: Vec<u8>,
        control_log: Vec<SetupPacket>,
        hid_reports: Vec<[u8; 8]>,
        bulk_fifo: Vec<u8>,
        bulk_stalled_once: bool,
        resets: Vec<u8>,
    }

    impl UsbDeviceCap for MockUsbDevice {
        fn device_desc(&self) -> DeviceDesc {
            self.desc
        }
        fn speed(&self) -> UsbSpeed {
            self.speed
        }
        fn config_desc(&self) -> &[u8] {
            &self.config
        }
        fn control_transfer(&mut self, setup: SetupPacket, data: &mut [u8], _timeout_ms: u32) -> Result<usize, UsbError> {
            if usize::from(setup.length) != data.len() {
                return Err(UsbError::InvalidArg);
            }
            self.control_log.push(setup);
            if setup.device_to_host() {
                // Return deterministic mock descriptor / class reply bytes.
                for (i, b) in data.iter_mut().enumerate() {
                    *b = (i as u8).wrapping_add(0x40);
                }
            }
            Ok(data.len())
        }
        fn bulk_in(&mut self, ep: u8, buf: &mut [u8], _timeout_ms: u32) -> Result<usize, UsbError> {
            if ep & 0x80 == 0 {
                return Err(UsbError::InvalidArg);
            }
            if !self.allowed_eps.contains(&ep) {
                return Err(UsbError::PermissionDenied);
            }
            if self.bulk_stalled_once {
                return Err(UsbError::Stall);
            }
            let n = buf.len().min(self.bulk_fifo.len());
            buf[..n].copy_from_slice(&self.bulk_fifo[..n]);
            self.bulk_fifo.drain(..n);
            Ok(n)
        }
        fn bulk_out(&mut self, ep: u8, data: &[u8], _timeout_ms: u32) -> Result<usize, UsbError> {
            if ep & 0x80 != 0 {
                return Err(UsbError::InvalidArg);
            }
            if !self.allowed_eps.contains(&ep) {
                return Err(UsbError::PermissionDenied);
            }
            self.bulk_fifo.extend_from_slice(data);
            Ok(data.len())
        }
        fn interrupt_in(&mut self, ep: u8, buf: &mut [u8], _timeout_ms: u32) -> Result<usize, UsbError> {
            if ep & 0x80 == 0 {
                return Err(UsbError::InvalidArg);
            }
            if !self.allowed_eps.contains(&ep) {
                return Err(UsbError::PermissionDenied);
            }
            let Some(report) = self.hid_reports.first().copied() else {
                return Err(UsbError::Timeout);
            };
            if buf.len() < report.len() {
                return Err(UsbError::Overflow);
            }
            self.hid_reports.remove(0);
            buf[..report.len()].copy_from_slice(&report);
            Ok(report.len())
        }
        fn reset_endpoint(&mut self, ep: u8) -> Result<(), UsbError> {
            if !self.allowed_eps.contains(&ep) {
                return Err(UsbError::PermissionDenied);
            }
            self.resets.push(ep);
            if ep == 0x82 {
                self.bulk_stalled_once = false;
            }
            Ok(())
        }
    }

    /// A 100% safe USB HID + bulk probe operating strictly via `UsbDeviceCap`.
    fn safe_usb_hid_and_cdc_probe<U: UsbDeviceCap>(dev: &mut U) -> Result<(Vec<VirtioInputEvent>, Vec<u8>), UsbError> {
        let desc = dev.device_desc();
        if desc.vendor == 0 || desc.configs == 0 {
            return Err(UsbError::InvalidArg);
        }
        let summary = summarize_config(dev.config_desc()).ok_or(UsbError::InvalidArg)?;
        let boot_kbd = summary
            .hid
            .iter()
            .flatten()
            .find(|h| h.protocol == HID_PROTOCOL_KEYBOARD)
            .ok_or(UsbError::InvalidArg)?;

        // Configure device and switch HID interface to boot protocol + idle 0.
        dev.control_transfer(SetupPacket::set_configuration(summary.value), &mut [], 100)?;
        dev.control_transfer(SetupPacket::hid_set_protocol(boot_kbd.interface, 0), &mut [], 100)?;
        dev.control_transfer(SetupPacket::hid_set_idle(boot_kbd.interface), &mut [], 100)?;

        // Read one boot keyboard interrupt report and decode into evdev events.
        let mut raw = [0u8; 8];
        let n = dev.interrupt_in(boot_kbd.endpoint.address, &mut raw, 50)?;
        let mut kbd = KbdState::new();
        let mut events = Vec::new();
        kbd.report(&raw[..n], &mut |ev| events.push(ev));

        // Send a CDC bulk payload, recover cleanly from STALL on IN via reset_endpoint, and read back.
        dev.bulk_out(0x02, b"ping-cdc", 50)?;
        let mut echo = [0u8; 16];
        let got = match dev.bulk_in(0x82, &mut echo, 50) {
            Err(UsbError::Stall) => {
                dev.reset_endpoint(0x82)?;
                dev.bulk_in(0x82, &mut echo, 50)?
            }
            other => other?,
        };
        Ok((events, echo[..got].to_vec()))
    }

    #[test]
    fn usb_device_cap_mock_hid_and_cdc_probe_is_safe() {
        #[rustfmt::skip]
        let config = vec![
            // Configuration descriptor (value=1, 2 interfaces, wTotalLength=48)
            9, 2, 48, 0, 2, 1, 0, 0xA0, 50,
            // Interface 0: Boot HID keyboard + interrupt IN EP 0x81
            9, 4, 0, 0, 1, 3, 1, 1, 0,
            7, 5, 0x81, 3, 8, 0, 10,
            // Interface 1: CDC Data + bulk OUT EP 0x02 + bulk IN EP 0x82
            9, 4, 1, 0, 2, 0x0A, 0, 0, 0,
            7, 5, 0x02, 2, 64, 0, 0,
            7, 5, 0x82, 2, 64, 0, 0,
        ];
        let mut mock = MockUsbDevice {
            desc: DeviceDesc { usb_bcd: 0x0200, class: 0, max_packet0: 64, vendor: 0x046d, product: 0xc52b, configs: 1 },
            speed: UsbSpeed::Full,
            config,
            allowed_eps: vec![0x81, 0x02, 0x82],
            control_log: Vec::new(),
            hid_reports: vec![[0x02, 0x00, 0x04, 0, 0, 0, 0, 0]], // Left Shift + 'A'
            bulk_fifo: Vec::new(),
            bulk_stalled_once: true,
            resets: Vec::new(),
        };

        let (events, echo) = safe_usb_hid_and_cdc_probe(&mut mock).expect("safe USB probe succeeds");
        assert_eq!(
            events,
            [
                VirtioInputEvent::new(EV_KEY, 42, 1), // Left Shift
                VirtioInputEvent::new(EV_KEY, 30, 1), // 'A'
                VirtioInputEvent::new(EV_SYN, 0, 0),
            ]
        );
        assert_eq!(echo, b"ping-cdc");
        assert_eq!(mock.control_log.len(), 3, "SET_CONFIGURATION, SET_PROTOCOL, SET_IDLE sent");
        assert_eq!(mock.resets, [0x82], "STALL recovery reset bulk IN endpoint 0x82");

        // Capability bounds checks: unauthorized endpoint, wrong direction, mismatched setup length.
        assert_eq!(mock.bulk_in(0x83, &mut [0u8; 4], 10), Err(UsbError::PermissionDenied));
        assert_eq!(mock.bulk_in(0x02, &mut [0u8; 4], 10), Err(UsbError::InvalidArg));
        assert_eq!(mock.bulk_out(0x82, b"x", 10), Err(UsbError::InvalidArg));
        assert_eq!(mock.control_transfer(SetupPacket::new(0x80, 6, 0, 0, 8), &mut [0u8; 4], 10), Err(UsbError::InvalidArg));
        assert_eq!(mock.interrupt_in(0x81, &mut [0u8; 8], 10), Err(UsbError::Timeout));

        // Verify UsbDeviceCap remains object-safe (`dyn UsbDeviceCap + Send`) and default methods work cleanly.
        let mut boxed: alloc::boxed::Box<dyn UsbDeviceCap + Send> = alloc::boxed::Box::new(mock);
        assert!(boxed.is_connected());
        assert_eq!(boxed.mfindex(), 0);
        assert_eq!(boxed.set_interface(0, 1), Err(UsbError::PermissionDenied));
        assert_eq!(boxed.interrupt_out(0x01, b"x", 10), Err(UsbError::PermissionDenied));
        assert_eq!(boxed.get_string_ascii(0, &mut [0u8; 8]), Err(UsbError::InvalidArg));
    }
}
