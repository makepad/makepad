//! The non-secure watchdog, rk3566.rk3566-soc-io-map "Watchdog", and the deadline of a boot
//! trial. The watchdog cannot be stopped, so one a loader left running is fed. A board that
//! must fall back to another boot slot arms it itself.
#![forbid(unsafe_code)]

use super::cru::{Block, Cru, XIN24M_HZ};
use core::sync::atomic::{AtomicU64, Ordering};
use makepad_os_rk3399_soc::{mmio::MmioSpace, tsadc_pwm_wdt::{wdt_top, WDT_CR, WDT_CRR, WDT_EN, WDT_KICK, WDT_TORR}, SocError, SocResult};

pub const BASE: u64 = 0xfe60_0000;
/// Much shorter than any period: a loader's is unknown.
pub const FEED_NS: u64 = 100_000_000;
/// The least the armed period lasts. The next one the block has is 2^(16 + 13) counts of the
/// crystal, 22.37 s.
pub const PERIOD_MS: u64 = 20_000;
/// How long before that the kernel resets by itself, whatever it still waits for.
const RESET_MARGIN_MS: u64 = 2_000;

/// Whether it counts. A gated block is not read.
pub fn is_running<M: MmioSpace>(io: &M) -> bool {
    Cru::new(io).is_enabled(Block::Watchdog) == Ok(true) && io.read32(BASE + WDT_CR) & WDT_EN != 0
}

pub fn feed(io: &impl MmioSpace) { io.write32(BASE + WDT_CRR, WDT_KICK); }

/// When a reset must come at the latest to be ahead of an armed watchdog that was fed at `fed_ns`.
pub fn last_reset_ns(fed_ns: u64) -> u64 { fed_ns.saturating_add((PERIOD_MS - RESET_MARGIN_MS) * 1_000_000) }

/// Proof that `arm` succeeded, with the period in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Armed(u64);

impl Armed {
    pub fn period_ms(self) -> u64 { self.0 }
}

/// Starts it, to reset the SoC with no interrupt first. Fails unless the period and the mode read back: a loader's may have stayed.
pub fn arm<M: MmioSpace>(io: &M) -> SocResult<Armed> {
    let (top, period_ms) = wdt_top(XIN24M_HZ, PERIOD_MS)?;
    Cru::new(io).enable(Block::Watchdog)?;
    io.write32(BASE + WDT_TORR, top | top << 4);
    // The counter takes the new period from the restart.
    feed(io);
    io.write32(BASE + WDT_CR, WDT_EN);
    // Enabled, and bit 1, the interrupt before the reset, clear.
    let armed = is_running(io) && io.read32(BASE + WDT_CR) & 3 == WDT_EN && io.read32(BASE + WDT_TORR) & 0xf == top;
    if armed { Ok(Armed(period_ms)) } else { Err(SocError::Io) }
}

/// The time a kernel on trial has to prove itself. Past the deadline no core feeds the watchdog
/// any more, so the board resets even if the core that should reset it is stuck.
pub struct Trial(AtomicU64);

impl Trial {
    // Every other value is the deadline.
    const OFF: u64 = 0;
    const VERIFIED: u64 = u64::MAX;
    const HUNG: u64 = u64::MAX - 1;

    pub const fn new() -> Self { Self(AtomicU64::new(Self::OFF)) }

    pub fn begin(&self, now_ns: u64, secs: u32) {
        let end = now_ns.saturating_add(u64::from(secs) * 1_000_000_000);
        self.0.store(end.clamp(1, Self::HUNG - 1), Ordering::Release);
    }

    /// Whether this boot began a trial, whatever became of it.
    pub fn begun(&self) -> bool { self.0.load(Ordering::Acquire) != Self::OFF }

    /// The trial ended well.
    pub fn is_verified(&self) -> bool { self.0.load(Ordering::Acquire) == Self::VERIFIED }

    pub fn may_feed(&self, now_ns: u64) -> bool {
        match self.0.load(Ordering::Acquire) {
            Self::OFF | Self::VERIFIED => true,
            Self::HUNG => false,
            end => now_ns < end,
        }
    }

    /// The deadline has passed. A deliberate hang leaves the reset to the watchdog.
    pub fn expired(&self, now_ns: u64) -> bool {
        !self.may_feed(now_ns) && self.0.load(Ordering::Acquire) != Self::HUNG
    }

    /// Whether no deadline comes within `ns`.
    pub fn has_left(&self, now_ns: u64, ns: u64) -> bool { self.may_feed(now_ns.saturating_add(ns)) }

    /// What is left until the deadline. `None` without one.
    pub fn left_ns(&self, now_ns: u64) -> Option<u64> {
        match self.0.load(Ordering::Acquire) {
            Self::OFF | Self::VERIFIED | Self::HUNG => None,
            end => Some(end.saturating_sub(now_ns)),
        }
    }

    /// Ends the trial well. False without a trial, or too late.
    pub fn mark_verified(&self, now_ns: u64) -> bool {
        let end = self.0.load(Ordering::Acquire);
        end != Self::OFF && end != Self::HUNG && now_ns < end
            && self.0.compare_exchange(end, Self::VERIFIED, Ordering::AcqRel, Ordering::Relaxed).is_ok()
    }

    /// No core feeds the watchdog from here on, and nothing but the watchdog resets.
    pub fn hang(&self) { self.0.store(Self::HUNG, Ordering::Release); }
}

impl Default for Trial {
    fn default() -> Self { Self::new() }
}
