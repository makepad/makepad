//! The kernel's side of `makepad_os_core::drv`: what a driver's logic in the core crate is
//! given to reach its device.
//!
//! - `BarMmio`: one mapped register block, every access volatile.
//! - `KDma`: buffers of the coherent DMA pool (`mm::dma`). The bus address is the physical
//!   address. Threads only: the pool's lock sleeps.
//! - `KClock`: the monotonic clock, and a sleep on the word the device's interrupt handler
//!   counts in (`pci::irq_seq_word`).
//!
//! Cost: a register access is one load or store; a DMA word access is a bounds check and one
//! load or store; nothing here allocates except `KDma::alloc`.

use crate::arch::x86_64::time::monotonic_ns;
use crate::mm::dma;
use crate::sched::futex::futex_wait;
use core::sync::atomic::{AtomicU32, Ordering};
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::hal::HalError;
use makepad_os_core::pci::DMA_FLAG_BELOW_4G;

/// A device's register block at kernel address `base`.
#[derive(Clone, Copy)]
pub struct BarMmio {
    base: u64,
}

impl BarMmio {
    /// # Safety
    /// `base` is a register block mapped uncached (`pci::map_bar`) that stays mapped while this
    /// value is used, and every offset the driver passes lies inside it.
    pub const unsafe fn new(base: u64) -> Self {
        Self { base }
    }

    fn at(&self, off: u32) -> u64 {
        self.base + u64::from(off)
    }
}

impl Mmio for BarMmio {
    fn r8(&self, off: u32) -> u8 {
        unsafe { (self.at(off) as *const u8).read_volatile() }
    }
    fn r16(&self, off: u32) -> u16 {
        unsafe { (self.at(off) as *const u16).read_volatile() }
    }
    fn r32(&self, off: u32) -> u32 {
        unsafe { (self.at(off) as *const u32).read_volatile() }
    }
    fn w8(&self, off: u32, v: u8) {
        unsafe { (self.at(off) as *mut u8).write_volatile(v) }
    }
    fn w16(&self, off: u32, v: u16) {
        unsafe { (self.at(off) as *mut u16).write_volatile(v) }
    }
    fn w32(&self, off: u32, v: u32) {
        unsafe { (self.at(off) as *mut u32).write_volatile(v) }
    }
}

/// One buffer of the DMA pool. The device reads and writes it while the driver does, so it is
/// reached through its address only, never as a slice.
pub struct KDmaBuf {
    va: u64,
    bus: u64,
    len: usize,
}

impl KDmaBuf {
    /// The address of `len` bytes at `off`. An access outside the buffer is a driver bug and
    /// stops the kernel before it touches memory the buffer does not own.
    fn at(&self, off: usize, len: usize) -> *mut u8 {
        assert!(off.checked_add(len).is_some_and(|end| end <= self.len), "DMA access of {} bytes at {} in a buffer of {}", len, off, self.len);
        (self.va + off as u64) as *mut u8
    }
}

impl DmaMem for KDmaBuf {
    fn bus(&self) -> u64 {
        self.bus
    }
    fn len(&self) -> usize {
        self.len
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        unsafe { core::ptr::copy_nonoverlapping(self.at(off, dst.len()), dst.as_mut_ptr(), dst.len()) }
    }
    fn write(&self, off: usize, src: &[u8]) {
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), self.at(off, src.len()), src.len()) }
    }
    fn r32(&self, off: usize) -> u32 {
        u32::from_le_bytes(unsafe { (self.at(off, 4) as *const [u8; 4]).read_volatile() })
    }
    fn w32(&self, off: usize, v: u32) {
        unsafe { (self.at(off, 4) as *mut [u8; 4]).write_volatile(v.to_le_bytes()) }
    }
    fn r64(&self, off: usize) -> u64 {
        u64::from_le_bytes(unsafe { (self.at(off, 8) as *const [u8; 8]).read_volatile() })
    }
    fn w64(&self, off: usize, v: u64) {
        unsafe { (self.at(off, 8) as *mut [u8; 8]).write_volatile(v.to_le_bytes()) }
    }
}

/// The coherent DMA pool as `DmaAlloc`.
pub struct KDma;

impl DmaAlloc for KDma {
    type Buf = KDmaBuf;

    fn alloc(&mut self, bytes: usize, below_4g: bool) -> Result<KDmaBuf, HalError> {
        let (va, bus) = dma::alloc(bytes, if below_4g { DMA_FLAG_BELOW_4G } else { 0 })?;
        Ok(KDmaBuf { va, bus, len: bytes })
    }

    /// The device must have been told to stop using the buffer.
    fn free(&mut self, buf: KDmaBuf) {
        if let Err(e) = dma::free(buf.va) {
            kprintln!("[dma] the buffer at {:#x} was not freed: {:?}", buf.va, e);
        }
    }
}

/// The monotonic clock and a sleep on `word`, the counter the device's interrupt handler
/// increments and wakes.
///
/// `wait` remembers the count it last saw: an interrupt that came after the previous `wait`
/// returned (or after `new`) ends the next one at once, so a driver that checks its device
/// after every `wait` misses no wake. One waiter per clock.
pub struct KClock {
    word: &'static AtomicU32,
    seen: AtomicU32,
}

impl KClock {
    pub fn new(word: &'static AtomicU32) -> Self {
        Self { word, seen: AtomicU32::new(word.load(Ordering::Acquire)) }
    }
}

impl Clock for KClock {
    fn now_ns(&self) -> u64 {
        monotonic_ns()
    }
    fn wait(&self, ns: u64) {
        futex_wait(self.word, self.seen.load(Ordering::Relaxed), Some(ns));
        self.seen.store(self.word.load(Ordering::Acquire), Ordering::Relaxed);
    }
}
