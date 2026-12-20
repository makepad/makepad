//! The three seams a device driver's logic reaches hardware through: registers (`Mmio`),
//! device-visible memory (`DmaMem`, `DmaAlloc`) and time (`Clock`), plus the capability-scoped
//! safe wrappers ([`MmioBar`], [`DmaBuffer`], [`DmaSlice`], [`UsbDeviceCap`]).
//!
//! A driver's logic lives in `#![forbid(unsafe_code)]` crates written against these traits and
//! host-tested with mock devices. The kernel binds them to a mapped BAR (`PhysMmio`, gated behind
//! the `phys-mmio` feature), the coherent DMA pool and the monotonic clock.
//!
//! The driver contracts every attachment follows, all pure and allocation-free:
//! - [`resources`]: validated grants, dependency order and each device's progress contract;
//! - [`lifecycle`]: the per-device state machine and its generation-tagged proof tokens;
//! - [`deadline`]: nested operation deadlines and bounded polls;
//! - [`dma`]: DMA ownership, cache maintenance evidence, quarantine and direct device rings;
//! - [`irq`]: raw acknowledgement tokens, generation-checked routes and storm governance;
//! - [`mailbox`]: firmware endpoint scheduling with reserved mandatory-reply capacity;
//! - [`power`]: power-domain leases, performance votes and thermal bands;
//! - [`test_model`]: deterministic hardware models for host tests.
#![forbid(unsafe_code)]

use crate::flight_format::event_tag;
use crate::flight_ring::FlightEvent;
use crate::hal::HalError;

pub mod deadline;
pub mod dma;
pub mod irq;
pub mod lifecycle;
pub mod mailbox;
pub mod power;
pub mod resources;
pub mod test_model;

pub use deadline::{DeviceId, Generation};

#[cfg(feature = "phys-mmio")]
pub use crate::phys_mmio::PhysMmio;
pub use crate::safe_hw::{
    BoundedMmio, DmaBuffer, DmaFault, DmaSlice, MmioBar, MmioFault, UsbDeviceCap, UsbError,
};

/// One register block of a device. Offsets are bytes from its start.
pub trait Mmio {
    fn r8(&self, off: u32) -> u8;
    fn r16(&self, off: u32) -> u16;
    fn r32(&self, off: u32) -> u32;
    fn w8(&self, off: u32, v: u8);
    fn w16(&self, off: u32, v: u16);
    fn w32(&self, off: u32, v: u32);
    /// Two 32-bit reads, the low word first.
    fn r64(&self, off: u32) -> u64 {
        u64::from(self.r32(off)) | u64::from(self.r32(off + 4)) << 32
    }
    /// Two 32-bit writes, the low word first.
    fn w64(&self, off: u32, v: u64) {
        self.w32(off, v as u32);
        self.w32(off + 4, (v >> 32) as u32)
    }
}

impl<M: Mmio + ?Sized> Mmio for &M {
    fn r8(&self, off: u32) -> u8 { (**self).r8(off) }
    fn r16(&self, off: u32) -> u16 { (**self).r16(off) }
    fn r32(&self, off: u32) -> u32 { (**self).r32(off) }
    fn w8(&self, off: u32, v: u8) { (**self).w8(off, v) }
    fn w16(&self, off: u32, v: u16) { (**self).w16(off, v) }
    fn w32(&self, off: u32, v: u32) { (**self).w32(off, v) }
    fn r64(&self, off: u32) -> u64 { (**self).r64(off) }
    fn w64(&self, off: u32, v: u64) { (**self).w64(off, v) }
}

/// Device-visible memory: zeroed, physically contiguous, alive until `free`.
///
/// `bus` is the address the device is given for byte 0. The word accessors are little-endian,
/// as the devices lay their structures out, and take any byte offset inside the buffer.
pub trait DmaMem {
    fn bus(&self) -> u64;
    fn len(&self) -> usize;
    fn read(&self, off: usize, dst: &mut [u8]);
    fn write(&self, off: usize, src: &[u8]);
    fn r32(&self, off: usize) -> u32;
    fn w32(&self, off: usize, v: u32);
    fn r64(&self, off: usize) -> u64;
    fn w64(&self, off: usize, v: u64);
}

impl<D: DmaMem + ?Sized> DmaMem for &D {
    fn bus(&self) -> u64 { (**self).bus() }
    fn len(&self) -> usize { (**self).len() }
    fn read(&self, off: usize, dst: &mut [u8]) { (**self).read(off, dst) }
    fn write(&self, off: usize, src: &[u8]) { (**self).write(off, src) }
    fn r32(&self, off: usize) -> u32 { (**self).r32(off) }
    fn w32(&self, off: usize, v: u32) { (**self).w32(off, v) }
    fn r64(&self, off: usize) -> u64 { (**self).r64(off) }
    fn w64(&self, off: usize, v: u64) { (**self).w64(off, v) }
}

pub trait DmaAlloc {
    type Buf: DmaMem;
    /// A buffer of at least `bytes`; with `below_4g` its bus address fits 32 bits.
    fn alloc(&mut self, bytes: usize, below_4g: bool) -> Result<Self::Buf, HalError>;
    fn free(&mut self, buf: Self::Buf);
}

pub trait Clock {
    fn now_ns(&self) -> u64;
    /// Sleeps or spins until `wake` may have changed or `ns` passed.
    fn wait(&self, ns: u64);
}

/// Which part of the driver framework wrote a flight record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum FlightKind {
    Lifecycle = 1,
    Irq = 2,
    Dma = 3,
    Mailbox = 4,
    Power = 5,
    Thermal = 6,
}

/// A driver-framework diagnostic: its kind, the device, and two words each module defines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriverFlight {
    pub kind: FlightKind,
    pub device: DeviceId,
    pub arg0: u64,
    pub arg1: u64,
}

impl DriverFlight {
    /// The flight-ring event for the kernel's `source`; the tag's detail is the device id.
    pub const fn event(self, source: u16, now_ns: u64) -> FlightEvent {
        FlightEvent { tsc_ns: now_ns, tag: event_tag(source, self.kind as u16, self.device.0), arg0: self.arg0, arg1: self.arg1 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::RefCell;
    use std::vec::Vec;

    /// Four 32-bit registers and the order they were written in.
    struct Regs {
        words: RefCell<[u32; 4]>,
        written: RefCell<Vec<u32>>,
    }

    impl Mmio for Regs {
        fn r8(&self, off: u32) -> u8 {
            (self.r32(off & !3) >> ((off & 3) * 8)) as u8
        }
        fn r16(&self, off: u32) -> u16 {
            (self.r32(off & !3) >> ((off & 2) * 8)) as u16
        }
        fn r32(&self, off: u32) -> u32 {
            self.words.borrow()[off as usize / 4]
        }
        fn w8(&self, off: u32, v: u8) {
            let shift = (off & 3) * 8;
            self.w32(off & !3, (self.r32(off & !3) & !(0xFF << shift)) | u32::from(v) << shift)
        }
        fn w16(&self, off: u32, v: u16) {
            let shift = (off & 2) * 8;
            self.w32(off & !3, (self.r32(off & !3) & !(0xFFFF << shift)) | u32::from(v) << shift)
        }
        fn w32(&self, off: u32, v: u32) {
            self.words.borrow_mut()[off as usize / 4] = v;
            self.written.borrow_mut().push(off);
        }
    }

    #[test]
    fn mmio_64_bit_access_is_two_words_low_first() {
        let regs = Regs { words: RefCell::new([0; 4]), written: RefCell::new(Vec::new()) };
        regs.w64(4, 0x1122_3344_5566_7788);
        assert_eq!(*regs.words.borrow(), [0, 0x5566_7788, 0x1122_3344, 0], "the low word is at `off`, the high word at `off + 4`");
        assert_eq!(*regs.written.borrow(), [4, 8], "the low word is written first");
        assert_eq!(regs.r64(4), 0x1122_3344_5566_7788, "a 64-bit read joins the same two words");
        assert_eq!(regs.r64(8), 0x1122_3344, "a zero high word reads as a 32-bit value");
    }
}
