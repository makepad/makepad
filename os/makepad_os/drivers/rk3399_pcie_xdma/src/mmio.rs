//! Volatile MMIO for the board, and the Rockchip "hiword mask" write helper.

use makepad_os_core::drv::Mmio;

/// A mapped device register block: `base` is the virtual address the kernel mapped it at
/// (`mmio_map_phys`, device memory attributes), `len` its size in bytes.
pub struct PhysMmio {
    base: usize,
    len: usize,
}

impl PhysMmio {
    /// # Safety
    /// `base..base + len` must be a live device mapping for as long as this value exists, and
    /// nothing else may own that register block.
    pub const unsafe fn new(base: usize, len: usize) -> Self {
        Self { base, len }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn addr(&self, off: u32, size: usize) -> usize {
        let off = off as usize;
        assert!(off + size <= self.len && off % size == 0, "MMIO access out of range or unaligned");
        self.base + off
    }
}

impl Mmio for PhysMmio {
    fn r8(&self, off: u32) -> u8 {
        // SAFETY: in range of the mapping (checked), the constructor's contract covers the rest.
        unsafe { core::ptr::read_volatile(self.addr(off, 1) as *const u8) }
    }
    fn r16(&self, off: u32) -> u16 {
        // SAFETY: as above.
        unsafe { core::ptr::read_volatile(self.addr(off, 2) as *const u16) }
    }
    fn r32(&self, off: u32) -> u32 {
        // SAFETY: as above.
        unsafe { core::ptr::read_volatile(self.addr(off, 4) as *const u32) }
    }
    fn w8(&self, off: u32, v: u8) {
        // SAFETY: as above.
        unsafe { core::ptr::write_volatile(self.addr(off, 1) as *mut u8, v) }
    }
    fn w16(&self, off: u32, v: u16) {
        // SAFETY: as above.
        unsafe { core::ptr::write_volatile(self.addr(off, 2) as *mut u16, v) }
    }
    fn w32(&self, off: u32, v: u32) {
        // SAFETY: as above.
        unsafe { core::ptr::write_volatile(self.addr(off, 4) as *mut u32, v) }
    }
}

/// Rockchip GRF/CRU/client registers update only the bits whose mask bit (upper half) is set.
#[inline]
pub const fn hiword(mask: u32, val: u32) -> u32 {
    (mask << 16) | (val & mask)
}

/// Applies a hiword write to a 16-bit register image, as the hardware does.
#[inline]
pub const fn apply_hiword(old: u32, write: u32) -> u32 {
    let mask = write >> 16;
    (old & !mask & 0xffff) | (write & mask)
}

/// Polls `cond` every `step_ns` until it holds or `timeout_ns` passed (by `clock`).
pub fn poll(clock: &impl makepad_os_core::drv::Clock, timeout_ns: u64, step_ns: u64, mut cond: impl FnMut() -> bool) -> bool {
    let start = clock.now_ns();
    loop {
        if cond() {
            return true;
        }
        if clock.now_ns().wrapping_sub(start) >= timeout_ns {
            return cond();
        }
        clock.wait(step_ns);
    }
}

#[cfg(test)]
pub(crate) mod testclock {
    use core::cell::Cell;
    use makepad_os_core::drv::Clock;

    /// Virtual time: `wait` advances it, so timeouts run instantly in tests.
    #[derive(Default)]
    pub struct FakeClock {
        pub now: Cell<u64>,
    }

    impl Clock for FakeClock {
        fn now_ns(&self) -> u64 {
            self.now.get()
        }
        fn wait(&self, ns: u64) {
            self.now.set(self.now.get() + ns.max(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hiword_masks_and_applies() {
        assert_eq!(hiword(0x80, 0x80), 0x0080_0080, "GEN_SEL_2 encoding");
        assert_eq!(hiword(0x30, 0x10), 0x0030_0010, "lane field keeps only its bits");
        assert_eq!(apply_hiword(0xffff, hiword(0x0f, 0x05)), 0xfff5, "only masked bits change");
        assert_eq!(apply_hiword(0x1234, 0x0000_ffff), 0x1234, "no mask, no change");
    }
}
