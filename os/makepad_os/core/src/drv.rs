//! The three seams a device driver's logic reaches hardware through: registers (`Mmio`),
//! device-visible memory (`DmaMem`, `DmaAlloc`) and time (`Clock`).
//!
//! A driver's logic lives in this crate, written against these traits and host-tested with a
//! mock device in its own file. The kernel binds them to a mapped BAR, the coherent DMA pool
//! and the monotonic clock (`kernel/src/dev/mmio.rs`).
#![deny(unsafe_code)]

use crate::hal::HalError;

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
