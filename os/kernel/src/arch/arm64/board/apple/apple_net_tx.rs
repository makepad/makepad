//! One outstanding PAL frame, owned by the polling thread until the NIC accepts it, and how
//! long that thread may rest: [`NextPoll`] without an interrupt, [`NicLine`] with one.
#![forbid(unsafe_code)]

use super::house_policy::{IrqTrust, Verdict, MS, SEC};
use makepad_os_core::net_proto::{ETH_MAX_FRAME, ETH_MIN_FRAME};

pub(super) const FRAMES_PER_TICK: usize = 64;

/// The shortest wait wins across all NICs serviced by one worker.
#[derive(Clone, Copy, PartialOrd, Ord, PartialEq, Eq, Debug)]
pub(super) enum NextPoll { Drain, Active, Idle }

impl NextPoll {
    pub(super) fn after_batch(sent: usize, received: u64, tx: Option<&RawTx>) -> Self {
        if sent == FRAMES_PER_TICK || received == FRAMES_PER_TICK as u64 {
            Self::Drain
        } else if sent != 0 || received != 0 || tx.is_some_and(|t| t.pending != 0) {
            Self::Active
        } else {
            Self::Idle
        }
    }

    pub(super) fn wait_ns(self, bcm_ring_len: usize, elapsed_ns: u64) -> i64 {
        match self {
            Self::Drain => 0,
            Self::Active => 200_000,
            Self::Idle => {
                // BCM57762 posts all but one buffer. At 1 Gb/s each frame
                // occupies at least 84 bytes including FCS, preamble and gap.
                // Keep two batches in reserve for dispatch and first refill.
                const WIRE_NS: usize = (ETH_MIN_FRAME + 4 + 8 + 12) * 8;
                let budget = bcm_ring_len.saturating_sub(1 + 2 * FRAMES_PER_TICK) * WIRE_NS;
                (budget as u64).saturating_sub(elapsed_ns) as i64
            }
        }
    }
}

/// How often a link sample under way is moved on: one management frame takes up to 1.5 ms.
const LINK_STEP_NS: i64 = MS as i64;

/// The longest rest of a thread whose NICs all have a trusted interrupt: to the next whole
/// second, when it samples the link and looks for DMA faults anyway.
pub(super) fn trusted_rest_ns(polled_ns: i64, now: u64, sampling_link: bool) -> i64 {
    if sampling_link { polled_ns.max(LINK_STEP_NS) } else { (SEC - now % SEC) as i64 }
}

/// How far a NIC's message interrupt stands in for polling it. No hardware access.
///
/// The line is armed when a pass found the NIC idle, so a burst is polled as it always was and
/// costs one interrupt. The NIC writes its status block before it sends the message: a block
/// that moved says whether a wake was right, and whether one is missing.
///
/// Until a wake finds work, and from the first contradiction to the next good wake, the NIC
/// keeps its polling pace. A lost message costs one rest. [`IrqTrust`] ends it for good after
/// `DOUBT_LIMIT` contradictions in a row.
pub(super) struct NicLine {
    trust: IrqTrust,
    /// Unmasked, and not fired since.
    armed: bool,
    /// The thread slept since the last pass, so a message had its chance to wake it.
    rested: bool,
    trusted: bool,
    /// The last judged pass found work, whose message may still be on its way.
    echo: bool,
    /// What the last wake was good for.
    useful: bool,
}

impl NicLine {
    pub(super) fn new(now: u64) -> Self {
        Self { trust: IrqTrust::new(true, now), armed: false, rested: false, trusted: false, echo: false, useful: true }
    }

    pub(super) fn is_armed(&self) -> bool { self.armed }
    pub(super) fn is_trusted(&self) -> bool { self.trusted }
    /// Whether the last wake found work, for the interrupt controller's own bookkeeping.
    pub(super) fn was_useful(&self) -> bool { self.useful }
    pub(super) fn arm(&mut self) { self.armed = true; }
    pub(super) fn rested(&mut self) { self.rested = true; }

    /// The line was masked for its owner's sake: it has to prove itself again.
    pub(super) fn close(&mut self) { (self.armed, self.rested, self.trusted) = (false, false, false); }

    /// Weighs one pass: `fired`, the line did since it was armed; `moved`, the NIC had written
    /// its status block since the last pass.
    pub(super) fn judge(&mut self, fired: bool, moved: bool, now: u64) -> Verdict {
        let rested = core::mem::take(&mut self.rested);
        if !self.armed && !moved { return Verdict::Same; }
        let echo = core::mem::replace(&mut self.echo, moved);
        // Work found without a sleep before it proves nothing: its message had no time.
        let heard = self.armed && (fired || rested);
        self.trust.set_armed(heard);
        let verdict = self.trust.judge(fired, moved, now);
        if fired { (self.armed, self.useful) = (false, moved || echo); }
        if heard && fired != moved && !(fired && echo) { self.trusted = false; }
        if heard && fired && moved { self.trusted = true; }
        if verdict == Verdict::Off { self.close(); }
        verdict
    }
}

#[derive(Default)]
pub struct Traffic {
    pub elapsed_ns: u64,
    pub polls: u64,
    pub max_gap_ns: u64,
    pub sent: u64,
    pub bytes: u64,
    pub full_batches: u64,
    pub refused: u64,
    pub max_retry_ns: u64,
    pub received: u64,
    pub rx_lost: u64,
}

pub struct RawTx {
    frame: [u8; ETH_MAX_FRAME],
    pending: usize,
    refused_at: Option<u64>,
    start_ns: u64,
    last_ns: u64,
    traffic: Traffic,
}

impl RawTx {
    pub fn new(now_ns: u64) -> Self {
        Self { frame: [0; ETH_MAX_FRAME], pending: 0, refused_at: None, start_ns: now_ns, last_ns: now_ns, traffic: Traffic::default() }
    }

    /// The PAL validates frame lengths before enqueueing. Neither NIC consumes
    /// a refused frame. Yield to RX and retry it first on the next service pass.
    pub fn drain(&mut self, now_ns: u64, budget: usize, mut pop: impl FnMut(&mut [u8]) -> Option<usize>, mut send: impl FnMut(&[u8]) -> bool) {
        let t = &mut self.traffic;
        t.polls += 1;
        t.max_gap_ns = t.max_gap_ns.max(now_ns.saturating_sub(self.last_ns));
        self.last_ns = now_ns;
        if let Some(at) = self.refused_at {
            t.max_retry_ns = t.max_retry_ns.max(now_ns.saturating_sub(at));
        }
        for _ in 0..budget {
            if self.pending == 0 {
                let Some(len) = pop(&mut self.frame) else { return };
                self.pending = len;
            }
            if !send(&self.frame[..self.pending]) {
                self.refused_at.get_or_insert(now_ns);
                t.refused += 1;
                return;
            }
            t.sent += 1;
            t.bytes += self.pending as u64;
            self.pending = 0;
            self.refused_at = None;
        }
        t.full_batches += 1;
    }

    pub fn report(&mut self, received: u64, rx_lost: u64) -> Option<Traffic> {
        self.traffic.received += received;
        self.traffic.rx_lost += rx_lost;
        let elapsed = self.last_ns.saturating_sub(self.start_ns);
        if elapsed < 1_000_000_000 { return None }
        self.start_ns = self.last_ns;
        let mut t = core::mem::take(&mut self.traffic);
        t.elapsed_ns = elapsed;
        (t.sent != 0 || t.refused != 0 || t.rx_lost != 0).then_some(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_idle_gigabit_poll_leaves_two_batches_for_dispatch_and_refill() {
        let idle = NextPoll::after_batch(0, 0, None);
        let short = NextPoll::after_batch(0, 1, None);
        let full = NextPoll::after_batch(FRAMES_PER_TICK, 0, None);
        assert_eq!(idle.wait_ns(512, 0), 257_376);
        assert_eq!(idle.wait_ns(512, 12_000), 245_376);
        assert_eq!(idle.wait_ns(512, 258_000), 0);
        assert_eq!(idle.min(short).wait_ns(512, 0), 200_000);
        assert_eq!(short.min(full).wait_ns(512, 0), 0);
        assert_eq!(NextPoll::after_batch(0, FRAMES_PER_TICK as u64, None), full);
        assert_eq!(NextPoll::after_batch(1, 0, None), short);
    }

    /// One pass after a sleep on the armed line.
    fn slept(line: &mut NicLine, fired: bool, moved: bool) -> Verdict {
        line.arm();
        line.rested();
        line.judge(fired, moved, 0)
    }

    #[test]
    fn a_nic_is_polled_until_its_interrupt_brought_work() {
        let mut line = NicLine::new(0);
        assert!(!line.is_trusted());
        // Traffic before the line is armed says nothing about it.
        for _ in 0..100 { assert_eq!(line.judge(false, true, 0), Verdict::Same); }
        assert_eq!(slept(&mut line, false, false), Verdict::Same);
        assert!(!line.is_trusted() && line.is_armed());
        assert_eq!(slept(&mut line, true, true), Verdict::Live);
        assert!(line.is_trusted() && !line.is_armed(), "a message masks its line");
        assert_eq!(slept(&mut line, true, true), Verdict::Same);
        line.close();
        assert!(!line.is_trusted(), "another owner's start proves it again");
    }

    #[test]
    fn a_trusted_line_rests_past_the_step_down_window() {
        const STEP_DOWN_NS: i64 = 150 * MS as i64;
        assert!(trusted_rest_ns(257_376, 5 * SEC, false) > STEP_DOWN_NS);
        // Never past the second, and never zero.
        for now in [5 * SEC, 5 * SEC + 1, 6 * SEC - 1] { assert!((1..=SEC as i64).contains(&trusted_rest_ns(257_376, now, false))); }
        assert_eq!(trusted_rest_ns(257_376, 5 * SEC, true), LINK_STEP_NS);
    }

    #[test]
    fn a_silent_line_costs_one_rest_and_is_dropped_after_eight() {
        let mut line = NicLine::new(0);
        slept(&mut line, true, true);
        assert_eq!(slept(&mut line, false, true), Verdict::Same);
        assert!(!line.is_trusted(), "polled at once, not after eight long rests");
        slept(&mut line, true, true);
        assert!(line.is_trusted(), "one good wake makes up for it");
        for _ in 1..super::super::house_policy::DOUBT_LIMIT { assert_eq!(slept(&mut line, false, true), Verdict::Same); }
        assert_eq!(slept(&mut line, false, true), Verdict::Off);
        assert!(!line.is_trusted() && !line.is_armed());
        // A line that never worked goes the same way, polled all along.
        let mut dead = NicLine::new(0);
        let off = (1..).find(|_| { assert!(!dead.is_trusted()); slept(&mut dead, false, true) == Verdict::Off });
        assert_eq!(off, Some(super::super::house_policy::DOUBT_LIMIT as i32));
    }

    #[test]
    fn a_late_message_is_excused_once() {
        let mut line = NicLine::new(0);
        for _ in 0..100 {
            slept(&mut line, true, true);
            // The burst's rest is polled with the line masked. Its message fires on the next arm.
            line.judge(false, true, 0);
            line.judge(false, false, 0);
            assert_eq!(slept(&mut line, true, false), Verdict::Same);
            assert!(line.is_trusted() && line.was_useful());
        }
        for _ in 1..super::super::house_policy::DOUBT_LIMIT {
            assert_eq!(slept(&mut line, true, false), Verdict::Same);
            assert!(!line.is_trusted() && !line.was_useful());
        }
        assert_eq!(slept(&mut line, true, false), Verdict::Off);
    }

    #[test]
    fn work_that_overtook_the_sleep_is_no_contradiction() {
        let mut line = NicLine::new(0);
        slept(&mut line, true, true);
        for _ in 0..100 {
            line.arm();
            assert_eq!(line.judge(false, true, 0), Verdict::Same);
        }
        assert!(line.is_trusted());
    }

    #[test]
    fn refuses_once_per_pass_and_retries_before_dequeueing() {
        let mut tx = RawTx::new(0);
        let mut input = [b"a".as_slice(), b"second", b"3"].into_iter();
        let mut pop = |out: &mut [u8]| {
            let frame = input.next()?;
            out[..frame.len()].copy_from_slice(frame);
            Some(frame.len())
        };
        let mut attempts = 0;
        let mut send = |frame: &[u8]| {
            let expected = [b"a".as_slice(), b"second", b"second", b"second", b"3"];
            assert_eq!(frame, expected[attempts]);
            attempts += 1;
            !matches!(attempts, 2 | 3)
        };
        tx.drain(100, 8, &mut pop, &mut send);
        assert_eq!((tx.pending, tx.traffic.refused), (6, 1));
        assert!(tx.report(2, 0).is_none());
        tx.drain(1_000_000_100, 8, &mut pop, &mut send);
        assert_eq!(NextPoll::after_batch(0, 0, Some(&tx)), NextPoll::Active);
        let first = tx.report(1, 1).unwrap();
        assert_eq!((first.polls, first.sent, first.bytes, first.refused), (2, 1, 1, 2));
        assert_eq!((first.received, first.rx_lost, first.max_gap_ns), (3, 1, 1_000_000_000));
        tx.drain(2_000_000_100, 8, pop, send);
        let next = tx.report(0, 0).unwrap();
        assert_eq!((next.elapsed_ns, next.max_retry_ns), (1_000_000_000, 2_000_000_000));
        assert_eq!((tx.pending, next.sent, next.bytes, next.refused), (0, 2, 7, 0));
        assert_eq!(attempts, 5);
    }

    #[test]
    fn bounded_batch_and_no_idle_logs() {
        let mut tx = RawTx::new(0);
        tx.drain(1_000_000_000, 4, |_| None, |_| panic!());
        assert!(tx.report(0, 0).is_none());
        tx.drain(2_000_000_000, 4, |_| Some(1), |_| true);
        let t = tx.report(0, 0).unwrap();
        assert_eq!((t.sent, t.full_batches, t.polls), (4, 1, 1));
        tx.drain(3_000_000_000, 4, |_| None, |_| panic!());
        assert_eq!(tx.report(2, 1).unwrap().rx_lost, 1);
    }
}
