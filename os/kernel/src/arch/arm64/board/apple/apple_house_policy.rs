//! What decides when `apple-house` and `apple-svc` run, how far an interrupt line is trusted,
//! and how a reset, a teardown and a failed NIC proceed. No hardware access: the host tests
//! build this file.
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU32, Ordering};

pub const MS: u64 = 1_000_000;
pub const SEC: u64 = 1_000 * MS;

/// How often a source without a trusted interrupt is looked at while it has work.
pub const FAST_NS: u64 = MS;
/// The pace of a pointer that coasts on a timer, and for how long after its last event.
const COAST_STEP_NS: u64 = 4 * MS;
const COAST_NS: u64 = SEC;
/// How long a silent source that never interrupted is still polled at [`FAST_NS`].
pub const PROBATION_NS: u64 = 2 * SEC;
/// The look at a source whose interrupt should have announced its work. Longer than the CPU
/// clusters' 150 ms step-down window.
pub const GUARD_NS: u64 = SEC;
/// Consecutive passes that contradict a line before its source is polled for good.
pub const DOUBT_LIMIT: u8 = 8;

/// The next pass of a thread: the soonest deadline any of its sources named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Deadline(u64);

impl Deadline {
    pub const NEVER: Self = Self(u64::MAX);

    pub fn at(self, ns: u64) -> Self { Self(self.0.min(ns)) }

    /// How long to sleep from `now`, at most `limit`.
    pub fn sleep_ns(self, now: u64, limit: u64) -> u64 { self.0.saturating_sub(now).min(limit) }
}

/// What `apple-house` waits for besides its wake word.
#[derive(Clone, Copy, Debug)]
pub struct HouseWork {
    /// A USB console session is moving bytes, or somebody reads the terminal.
    pub console_busy: bool,
    /// The console port is up, though nobody may be on it.
    pub console_present: bool,
    /// The port's interrupt announces its events, and the log its text: neither needs a look.
    pub console_irq_live: bool,
    /// The video rails' release may be under way: PMP answers within a few passes.
    pub settling: bool,
}

const SETTLE_NS: u64 = 4 * MS;

/// The console port without a trusted interrupt. Enumeration starts at the slow pace, and the
/// first bus event makes the port busy.
const CONSOLE_BUSY_NS: u64 = MS;
const CONSOLE_IDLE_NS: u64 = 250 * MS;

/// The next housekeeping pass: the next whole second (watchdog feed, trial, telemetry), or
/// the console port sooner.
pub fn house_deadline(now: u64, work: HouseWork) -> Deadline {
    let mut second = Deadline::NEVER.at((now / SEC + 1) * SEC);
    if work.settling { second = second.at(now.saturating_add(SETTLE_NS)); }
    if work.console_irq_live {
        second
    } else if work.console_busy {
        second.at(now.saturating_add(CONSOLE_BUSY_NS))
    } else if work.console_present {
        second.at(now.saturating_add(CONSOLE_IDLE_NS))
    } else {
        second
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict { Same, Live, Off }

/// How far a device's interrupt may stand in for polling it.
#[derive(Clone, Copy, Debug)]
pub struct IrqTrust {
    armed: bool,
    live: bool,
    off: bool,
    doubt: u8,
    /// The last judged pass found work. An event it took before the line was unmasked may
    /// still raise it once.
    echo: bool,
    last_work: u64,
}

impl IrqTrust {
    /// `routed`: the device has a line at all.
    pub const fn new(routed: bool, now: u64) -> Self {
        Self { armed: false, live: false, off: !routed, doubt: 0, echo: false, last_work: now }
    }

    pub fn is_off(&self) -> bool { self.off }
    pub fn is_live(&self) -> bool { self.live && self.armed }

    /// The line was unmasked after a pass, or could not be.
    pub fn set_armed(&mut self, armed: bool) { self.armed = armed && !self.off; }

    /// The line is not used again.
    pub fn give_up(&mut self) { (self.off, self.armed, self.live) = (true, false, false); }

    /// Work no interrupt could announce, such as a timer's: keeps the pace, says nothing about
    /// the line.
    pub fn note_work(&mut self, now: u64) { self.last_work = now; }

    /// Weighs one pass: `woken`, the line fired since it was armed; `work`, the device had
    /// something to do. A wake that finds work proves the line. Work it never announced, or a
    /// wake for nothing, counts against it.
    pub fn judge(&mut self, woken: bool, work: bool, now: u64) -> Verdict {
        if work { self.last_work = now; }
        let echo = core::mem::replace(&mut self.echo, work);
        if !self.armed { return Verdict::Same; }
        if woken && work {
            let first = !self.live;
            (self.live, self.doubt) = (true, 0);
            return if first { Verdict::Live } else { Verdict::Same };
        }
        if work && !woken || woken && !work && !echo {
            self.doubt += 1;
            if self.doubt >= DOUBT_LIMIT {
                self.give_up();
                return Verdict::Off;
            }
        }
        Verdict::Same
    }

    /// The longest gap to the next pass. `attached`: a device may report input at any moment,
    /// so without a proven line it keeps the fast pace.
    pub fn interval(&self, attached: bool, now: u64) -> u64 {
        if self.is_live() {
            GUARD_NS
        } else if attached || now.saturating_sub(self.last_work) < PROBATION_NS {
            FAST_NS
        } else if self.armed {
            GUARD_NS
        } else {
            // Nothing announces a newly plugged device here.
            GUARD_NS / 4
        }
    }

    /// The next step of a pointer that may coast after its last event: a driver's timer moves
    /// it, not its interrupt. `None` once it came to rest.
    pub fn coasting(&self, now: u64) -> Option<u64> {
        (now.saturating_sub(self.last_work) < COAST_NS).then(|| now.saturating_add(COAST_STEP_NS))
    }
}

/// Whether a line still delivers, as the callers that sleep on it for one job see it: a job found
/// done at the end of a full timeout woke nobody. A few in a row and they poll, until it delivers
/// again.
pub struct MissedIrqs(AtomicU32);

impl MissedIrqs {
    /// One may be an interrupt that raced the timeout. This many in a row are not.
    pub const LIMIT: u32 = 3;

    pub const fn new() -> Self { Self(AtomicU32::new(0)) }

    pub fn delivered(&self) { self.0.store(0, Ordering::Relaxed); }

    /// A job was done although only a timeout ended its wait.
    pub fn missed(&self) { self.0.fetch_add(1, Ordering::Relaxed); }

    pub fn trusted(&self) -> bool { self.0.load(Ordering::Relaxed) < Self::LIMIT }
}

/// Resets in a row, each before its boot proved stable, that end in recovery.
pub const WDT_RESET_LIMIT: u8 = 3;
/// A boot which ran this long is stable.
pub const STABLE_BOOT_NS: u64 = 120 * SEC;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootVerdict {
    /// Start the resident with this count on record.
    Launch { count: u8 },
    /// Hold recovery. The record is cleared, so the next boot tries the resident again.
    Hold,
}

/// Decides a boot from the stored count of starts that never proved stable. An unreadable
/// record counts as none: a damaged byte must not keep a healthy machine in recovery. A pending
/// trial counts its own tries, so its starts are not counted here; a hold asked for still holds.
pub fn judge_boot(stored: Option<&[u8]>, hold_requested: bool, trial: bool) -> BootVerdict {
    if trial { return if hold_requested { BootVerdict::Hold } else { BootVerdict::Launch { count: 0 } }; }
    let count = match stored {
        Some(&[digit @ b'0'..=b'9']) => digit - b'0',
        _ => 0,
    };
    if hold_requested || count >= WDT_RESET_LIMIT { BootVerdict::Hold } else { BootVerdict::Launch { count: count + 1 } }
}

/// The steps of a reboot, in order. A step is entered once and never left backwards.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Teardown {
    Open = 0,
    /// No new flash, store or NIC work is admitted.
    Closed = 1,
    /// NIC and SMC workers are stopped: the service thread may take the machine down.
    Drained = 2,
    /// The service thread owns the machine.
    Final = 3,
}

pub struct TeardownLatch(AtomicU32);

impl TeardownLatch {
    pub const fn new() -> Self { Self(AtomicU32::new(Teardown::Open as u32)) }

    pub fn is_open(&self) -> bool { self.0.load(Ordering::Acquire) == Teardown::Open as u32 }

    pub fn reached(&self, step: Teardown) -> bool { self.0.load(Ordering::Acquire) >= step as u32 }

    /// Enters `step` from the one before it. False when it was entered already or comes too early.
    pub fn advance(&self, step: Teardown) -> bool {
        let to = step as u32;
        to != 0 && self.0.compare_exchange(to - 1, to, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }
}

/// The life of a NIC across DMA faults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NicHealth {
    Running,
    /// Stopped, its stream off: a start is due at `at_ns`.
    Restart { at_ns: u64 },
    /// The stop was not confirmed. Its buffers stay pinned and it never starts again.
    Quarantined,
}

/// Restarts a faulted NIC, each in a row after twice the wait, for as long as it can be
/// stopped safely.
#[derive(Clone, Copy, Debug)]
pub struct NicRecovery {
    health: NicHealth,
    failures: u32,
    started_ns: u64,
}

const NIC_RETRY_NS: u64 = 250 * MS;
const NIC_RETRY_MAX_NS: u64 = 60 * SEC;
/// A NIC that ran this long starts the next series of waits afresh.
const NIC_STEADY_NS: u64 = 60 * SEC;

impl NicRecovery {
    pub const fn new(now: u64) -> Self { Self { health: NicHealth::Running, failures: 0, started_ns: now } }

    pub fn health(&self) -> NicHealth { self.health }

    fn retry_at(&mut self, now: u64) {
        let wait = NIC_RETRY_NS.saturating_mul(1 << self.failures.min(16)).min(NIC_RETRY_MAX_NS);
        self.failures += 1;
        self.health = NicHealth::Restart { at_ns: now.saturating_add(wait) };
    }

    /// The NIC faulted and was stopped. `quiet`: its engines and its stream are confirmed off.
    pub fn faulted(&mut self, quiet: bool, now: u64) {
        if self.health != NicHealth::Running { return; }
        if !quiet {
            self.health = NicHealth::Quarantined;
            return;
        }
        if now.saturating_sub(self.started_ns) >= NIC_STEADY_NS { self.failures = 0; }
        self.retry_at(now);
    }

    pub fn due(&self, now: u64) -> bool { matches!(self.health, NicHealth::Restart { at_ns } if now >= at_ns) }

    /// How the start [`Self::due`] asked for went. `quiet`: a failed one left no DMA running.
    pub fn restarted(&mut self, ok: bool, quiet: bool, now: u64) {
        if !matches!(self.health, NicHealth::Restart { .. }) { return; }
        if ok {
            (self.health, self.started_ns) = (NicHealth::Running, now);
        } else if quiet {
            self.retry_at(now);
        } else {
            self.health = NicHealth::Quarantined;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEP_DOWN_NS: u64 = 150 * MS;

    #[test]
    fn idle_house_sleeps_through_the_step_down_window() {
        let idle = HouseWork { console_busy: false, console_present: false, console_irq_live: false, settling: false };
        let now = 7 * SEC;
        assert_eq!(house_deadline(now, idle).sleep_ns(now, u64::MAX), SEC);
        let attached = HouseWork { console_present: true, ..idle };
        assert!(house_deadline(now, attached).sleep_ns(now, u64::MAX) > STEP_DOWN_NS);
        // The second stays the bound, so the watchdog feed never waits for the console.
        let late = 8 * SEC - 3 * MS;
        assert_eq!(house_deadline(late, attached).sleep_ns(late, u64::MAX), 3 * MS);
        let busy = HouseWork { console_busy: true, ..attached };
        assert_eq!(house_deadline(now, busy).sleep_ns(now, u64::MAX), MS);
        // The port's own interrupt ends both paces and leaves the safety pass of every second.
        for work in [attached, busy] {
            assert_eq!(house_deadline(now, HouseWork { console_irq_live: true, ..work }).sleep_ns(now, u64::MAX), SEC);
        }
        assert_eq!(house_deadline(now, HouseWork { settling: true, ..idle }).sleep_ns(now, u64::MAX), SETTLE_NS);
        // A clock rung due sooner still wins.
        assert_eq!(house_deadline(now, idle).sleep_ns(now, 4 * MS), 4 * MS);
        assert_eq!(Deadline::NEVER.at(now).at(now + 5).sleep_ns(now + 9, SEC), 0);
    }

    #[test]
    fn a_proven_or_silent_line_replaces_the_millisecond_poll() {
        let mut irq = IrqTrust::new(true, 0);
        irq.set_armed(true);
        assert_eq!(irq.interval(false, 0), FAST_NS);
        assert_eq!(irq.interval(false, PROBATION_NS), GUARD_NS, "a headless display and an empty port go quiet");
        assert_eq!(irq.interval(true, PROBATION_NS), FAST_NS, "input is not left to an unproven line");
        assert_eq!(irq.judge(true, true, 3 * SEC), Verdict::Live);
        assert_eq!(irq.interval(true, 3 * SEC), GUARD_NS, "a proven line does not linger after work");
        // A coasting pointer moves on a timer: its driver asks for the steps, and the line is not blamed.
        irq.note_work(4 * SEC);
        assert_eq!(irq.interval(true, 4 * SEC), GUARD_NS);
        assert_eq!(irq.coasting(4 * SEC), Some(4 * SEC + COAST_STEP_NS));
        assert_eq!(irq.coasting(5 * SEC), None);
    }

    #[test]
    fn a_contradicted_line_falls_back_to_polling() {
        for (woken, work) in [(true, false), (false, true)] {
            let mut irq = IrqTrust::new(true, 0);
            irq.set_armed(true);
            irq.judge(true, true, 0);
            // The first empty wake may be the echo of the work before it.
            if !work { assert_eq!(irq.judge(woken, work, SEC), Verdict::Same); }
            for _ in 1..DOUBT_LIMIT { assert_eq!(irq.judge(woken, work, SEC), Verdict::Same); }
            assert_eq!(irq.judge(woken, work, SEC), Verdict::Off);
            irq.set_armed(true);
            assert!(irq.is_off());
            assert_eq!(irq.interval(true, 60 * SEC), FAST_NS);
            assert!(irq.interval(false, 60 * SEC) > STEP_DOWN_NS);
        }
        // One good wake clears the doubt.
        let mut irq = IrqTrust::new(true, 0);
        irq.set_armed(true);
        for _ in 0..4 * DOUBT_LIMIT {
            irq.judge(true, false, 0);
            irq.judge(true, true, 0);
        }
        assert!(!irq.is_off());
        assert!(IrqTrust::new(false, 0).is_off());
        // An owner that saw the line miss an event ends it at once.
        irq.give_up();
        irq.set_armed(true);
        assert!(irq.is_off() && !irq.is_live());
        assert_eq!(irq.interval(true, 60 * SEC), FAST_NS);
    }

    #[test]
    fn a_line_that_misses_jobs_in_a_row_is_polled_until_it_delivers() {
        let line = MissedIrqs::new();
        for _ in 1..MissedIrqs::LIMIT { line.missed(); }
        assert!(line.trusted());
        line.delivered();
        for _ in 1..MissedIrqs::LIMIT { line.missed(); }
        assert!(line.trusted(), "only misses in a row count");
        line.missed();
        assert!(!line.trusted());
        line.delivered();
        assert!(line.trusted());
    }

    #[test]
    fn repeated_resets_hold_recovery_once() {
        const { assert!(STABLE_BOOT_NS > 30 * SEC, "a hang the watchdog ends is no stable boot") };
        let mut stored = None;
        for want in 1..=WDT_RESET_LIMIT {
            let BootVerdict::Launch { count } = judge_boot(stored.as_ref().map(<[u8; 1]>::as_slice), false, false) else { panic!("held at {want}") };
            assert_eq!(count, want);
            stored = Some([b'0' + count]);
        }
        assert_eq!(judge_boot(stored.as_ref().map(<[u8; 1]>::as_slice), false, false), BootVerdict::Hold);
        assert_eq!(judge_boot(None, false, false), BootVerdict::Launch { count: 1 });
        assert_eq!(judge_boot(Some(b"garbage"), false, false), BootVerdict::Launch { count: 1 });
        assert_eq!(judge_boot(None, true, false), BootVerdict::Hold);
        // A trial counts its own tries, and an operator's hold comes before it.
        assert_eq!(judge_boot(Some(b"9"), false, true), BootVerdict::Launch { count: 0 });
        assert_eq!(judge_boot(None, true, true), BootVerdict::Hold);
    }

    #[test]
    fn teardown_only_moves_forward() {
        let latch = TeardownLatch::new();
        assert!(latch.is_open() && !latch.advance(Teardown::Open));
        assert!(!latch.advance(Teardown::Drained), "workers stop only after admission closed");
        assert!(latch.advance(Teardown::Closed) && !latch.is_open());
        assert!(!latch.advance(Teardown::Closed), "a second request joins the first");
        assert!(latch.advance(Teardown::Drained) && latch.advance(Teardown::Final));
        for step in [Teardown::Open, Teardown::Closed, Teardown::Drained, Teardown::Final] {
            assert!(!latch.advance(step) && latch.reached(step));
        }
    }

    #[test]
    fn a_faulted_nic_restarts_with_growing_waits() {
        let mut nic = NicRecovery::new(0);
        assert!(!nic.due(u64::MAX));
        nic.faulted(true, SEC);
        assert_eq!(nic.health(), NicHealth::Restart { at_ns: SEC + NIC_RETRY_NS });
        assert!(!nic.due(SEC) && nic.due(SEC + NIC_RETRY_NS));
        nic.restarted(false, true, 2 * SEC);
        assert_eq!(nic.health(), NicHealth::Restart { at_ns: 2 * SEC + 2 * NIC_RETRY_NS });
        nic.restarted(true, true, 3 * SEC);
        assert_eq!(nic.health(), NicHealth::Running);
        // Steady for a minute: the series starts over.
        nic.faulted(true, 3 * SEC + NIC_STEADY_NS);
        assert!(nic.due(3 * SEC + NIC_STEADY_NS + NIC_RETRY_NS));
        for _ in 0..40 { nic.restarted(false, true, 0); }
        assert_eq!(nic.health(), NicHealth::Restart { at_ns: NIC_RETRY_MAX_NS });
    }

    #[test]
    fn an_unconfirmed_stop_quarantines_the_nic_for_good() {
        let mut nic = NicRecovery::new(0);
        nic.faulted(false, SEC);
        nic.restarted(true, true, 2 * SEC);
        nic.faulted(true, 3 * SEC);
        assert_eq!(nic.health(), NicHealth::Quarantined);
        assert!(!nic.due(u64::MAX));
        let mut nic = NicRecovery::new(0);
        nic.faulted(true, SEC);
        nic.restarted(false, false, 2 * SEC);
        assert_eq!(nic.health(), NicHealth::Quarantined);
    }
}
