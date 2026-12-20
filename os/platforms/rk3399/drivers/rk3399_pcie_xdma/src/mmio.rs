//! Rockchip "hiword mask" write helper and polling helper. Hardware MMIO is supplied by the
//! kernel via `makepad_os_core::drv::{Mmio, MmioBar, PhysMmio}` so this driver stays 100% safe
//! Rust.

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
