//! BCM2712 power manager, docs/hw-specs/rpi5-bcm2712-soc.md §2.6.
//! Reboot selection belongs to firmware. Do not overwrite the partition
//! scratch bits in PM_RSTS while arming a reset.
#![forbid(unsafe_code)]

use makepad_os_core::drv::Mmio;

pub const BASE: u64 = 0x10_7d20_0000;
const PASSWORD: u32 = 0x5a00_0000;
const RSTC: u32 = 0x1c;
const RSTS: u32 = 0x20;
const WDOG: u32 = 0x24;
const RESET_MODE: u32 = 0x30;
const FULL_RESET: u32 = 0x20;

/// How long a launch may take to its first frame: with a cold code cache the image compiles
/// everything it runs.
pub const LAUNCH_NS: u64 = 180_000_000_000;

/// Periodic reloads need a successful resident notification, or a launch (begun at `launched`)
/// that still has time for one.
pub fn reload_due(now: u64, last: u64, launched: u64, first_frame: bool, verified: bool, failed: bool) -> bool {
    let launching = now.wrapping_sub(launched) < LAUNCH_NS;
    !failed && (first_frame || verified || launching) && now.wrapping_sub(last) >= 3_000_000_000
}

pub struct Watchdog<M>(M);

impl<M: Mmio> Watchdog<M> {
    pub const fn new(regs: M) -> Self { Self(regs) }

    pub fn status(&self) -> u32 { self.0.r32(RSTS) }

    pub fn arm(&self, ms: u32) {
        self.kick(ms);
        let control = self.0.r32(RSTC) & 0x00ff_ffff;
        self.0.w32(RSTC, PASSWORD | (control & !RESET_MODE) | FULL_RESET);
    }

    /// The 20-bit down-counter runs at 65,536 Hz. Saturate rather than
    /// wrapping a 16-second request to zero.
    pub fn kick(&self, ms: u32) {
        let ticks = (u64::from(ms) * 65_536 / 1_000).clamp(1, 0x000f_ffff);
        self.0.w32(WDOG, PASSWORD | ticks as u32);
    }

    pub fn disarm(&self) { self.0.w32(RSTC, PASSWORD | 0x102); }

    /// Last resort after firmware reset returns. Stop heartbeat kicks first.
    pub fn reset(&self) {
        self.0.w32(WDOG, PASSWORD | 10);
        self.0.w32(RSTC, PASSWORD | FULL_RESET);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::uart_pl011::mock::Registers;

    #[test]
    fn timer_cannot_keep_a_stalled_trial_or_exited_app_alive() {
        let last = u64::MAX - 1_000_000_000;
        let due = last.wrapping_add(3_000_000_000);
        let over = due.wrapping_sub(LAUNCH_NS);
        assert!(!reload_due(due, last, over, false, false, false));
        assert!(!reload_due(due - 1, last, over, true, true, false));
        assert!(reload_due(due, last, over, true, false, false));
        assert!(reload_due(due, last, over, false, true, false));
        assert!(!reload_due(due, last, over, true, true, true));
        // A cold launch lives until its own deadline, unless the image gave up.
        assert!(reload_due(due, last, over.wrapping_add(1), false, false, false));
        assert!(!reload_due(due - 1, last, over.wrapping_add(1), false, false, false));
        assert!(!reload_due(due, last, due, false, false, true));
    }

    #[test]
    fn arm_reload_disarm_and_force_reset_keep_reboot_partition() {
        let regs = Registers::default();
        regs.set(RSTS, 0x1005);
        regs.set(RSTC, 0xff00_0113);
        let wd = Watchdog::new(&regs);
        wd.arm(15_000);
        wd.kick(500);
        wd.disarm();
        wd.reset();
        assert_eq!(wd.status(), 0x1005);
        assert_eq!(&*regs.writes.borrow(), &[
            (WDOG, 0x5a0f_0000), (RSTC, 0x5a00_0123), (WDOG, 0x5a00_8000),
            (RSTC, 0x5a00_0102), (WDOG, 0x5a00_000a), (RSTC, 0x5a00_0020),
        ]);
    }

    #[test]
    fn timeout_rounding_and_saturation_fit_twenty_bits() {
        let regs = Registers::default();
        let wd = Watchdog::new(&regs);
        for (ms, ticks) in [(0, 1), (1, 65), (16_000, 0xfffff), (u32::MAX, 0xfffff)] {
            wd.kick(ms);
            assert_eq!(regs.r32(WDOG), PASSWORD | ticks);
        }
    }
}
