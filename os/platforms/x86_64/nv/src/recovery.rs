// SPDX-License-Identifier: MIT OR Apache-2.0
//! When a stopped GPU is booted again, and how often a failed flip is tried before that.
//!
//! On a GB202 every session draws through one queue, so a fault stops them all, and only a new
//! boot of the device clears it. That boot takes seconds: its owner runs it on a thread that may
//! wait and reports back here.
#![forbid(unsafe_code)]

use makepad_os_core::xhci::backoff::Backoff;

/// The wait before the first boot after a loss. Each further one waits twice as long, until the
/// GPU ran for `RESET_CALM_NS`.
const RESET_NS: u64 = 100_000_000;
const RESET_CALM_NS: u64 = 60_000_000_000;

/// The wait before a failed flip is tried again, doubled each time: 252 ms for all the tries.
const FLIP_NS: u64 = 4_000_000;
const FLIP_CALM_NS: u64 = 1_000_000_000;
const FLIP_TRIES: u32 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Running,
    /// Stopped, and the sessions do not know yet.
    Stopped,
    /// The sessions know. The next boot is planned.
    Waiting,
    Booting,
}

/// A device between its loss and the boot that brings it back.
#[derive(Debug)]
pub struct Recovery {
    state: State,
    boots: Backoff,
}

impl Default for Recovery {
    fn default() -> Self {
        Self { state: State::Running, boots: Backoff::new(RESET_NS, RESET_CALM_NS, u32::MAX) }
    }
}

impl Recovery {
    /// Nothing is given to the device while it is lost.
    pub fn is_lost(&self) -> bool {
        self.state != State::Running
    }

    /// The device stopped. Every session that finds out may say so.
    pub fn stopped(&mut self, now: u64) {
        if self.state == State::Running {
            self.state = State::Stopped;
            self.boots.stopped(now);
        }
    }

    /// True once for each loss: the sessions are told.
    pub fn take_report(&mut self) -> bool {
        let report = self.state == State::Stopped;
        if report {
            self.state = State::Waiting;
        }
        report
    }

    /// When the next boot is due.
    pub fn due(&self) -> Option<u64> {
        self.boots.due()
    }

    /// Boots tried since the GPU last ran calmly.
    pub fn tries(&self) -> u32 {
        self.boots.tries()
    }

    /// True when the caller boots the device now.
    pub fn begin(&mut self, now: u64) -> bool {
        let begin = self.state == State::Waiting && self.boots.is_due(now);
        if begin {
            self.state = State::Booting;
            self.boots.begin();
        }
        begin
    }

    pub fn is_booting(&self) -> bool {
        self.state == State::Booting
    }

    /// The device runs again, or stayed down and is booted once more after a longer wait.
    pub fn finished(&mut self, now: u64, runs: bool) {
        if runs {
            self.state = State::Running;
            self.boots.started(now);
        } else {
            self.state = State::Waiting;
            self.boots.failed(now);
        }
    }
}

/// The tries a display flip gets before its display counts as lost.
#[derive(Debug)]
pub struct FlipRetry(Backoff);

impl Default for FlipRetry {
    fn default() -> Self {
        Self(Backoff::new(FLIP_NS, FLIP_CALM_NS, FLIP_TRIES))
    }
}

impl FlipRetry {
    /// Whether the display may be asked now. False between a failure and its next try.
    pub fn may_try(&mut self, now: u64) -> bool {
        if self.0.is_due(now) {
            self.0.begin();
        }
        self.0.due().is_none()
    }

    /// When the next try is due.
    pub fn due(&self) -> Option<u64> {
        self.0.due()
    }

    /// A flip failed. False when it was the last try.
    pub fn failed(&mut self, now: u64) -> bool {
        self.0.stopped(now);
        self.0.started(now);
        self.0.due().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    #[test]
    fn a_lost_device_is_reported_once_and_booted_with_growing_waits() {
        let mut r = Recovery::default();
        let mut now = 5_000 * MS;
        assert!(!r.is_lost() && !r.take_report() && !r.begin(now));
        // Every session on the shared queue finds the same fault.
        r.stopped(now);
        r.stopped(now + MS);
        assert!(r.is_lost() && !r.begin(now + 200 * MS), "the sessions are told first");
        assert!(r.take_report() && !r.take_report());
        for wait in [100, 200, 400, 800, 1_600, 3_200, 6_400, 12_800, 12_800] {
            assert_eq!(r.due(), Some(now + wait * MS));
            assert!(!r.begin(now + wait * MS - 1));
            now += wait * MS;
            assert!(r.begin(now) && r.is_booting() && !r.begin(now));
            now += 3_000 * MS;
            r.finished(now, false);
            assert!(r.is_lost() && !r.take_report());
        }
        now += 12_800 * MS;
        assert!(r.begin(now));
        r.finished(now, true);
        assert!(!r.is_lost() && r.due().is_none());

        // A fault soon after keeps the long wait, one after a calm minute starts over.
        r.stopped(now + 1_000 * MS);
        assert_eq!(r.due(), Some(now + 13_800 * MS));
        assert!(r.take_report() && r.begin(now + 13_800 * MS));
        now += 13_800 * MS;
        r.finished(now, true);
        now += 60_000 * MS;
        r.stopped(now);
        assert_eq!(r.due(), Some(now + 100 * MS));
    }

    #[test]
    fn a_transient_flip_error_is_retried_and_a_lasting_one_gives_the_display_up() {
        let mut flips = FlipRetry::default();
        let mut now = 5_000 * MS;
        assert!(flips.may_try(now));
        for wait in [4, 8, 16, 32, 64, 128] {
            assert!(flips.failed(now));
            assert_eq!(flips.due(), Some(now + wait * MS));
            assert!(!flips.may_try(now + wait * MS - 1));
            now += wait * MS;
            assert!(flips.may_try(now) && flips.due().is_none());
        }
        assert!(!flips.failed(now), "no try is left");

        // Errors a calm second apart each start with all tries.
        let mut flips = FlipRetry::default();
        for _ in 0..20 {
            assert!(flips.failed(now));
            now += 4 * MS;
            assert!(flips.may_try(now));
            now += 1_000 * MS;
        }
    }
}
