//! Host-tested decisions behind the Apple Silicon power and service code. No MMIO.
//!
//! [`VideoIdle`] says when the resident encoder's rail votes have gone unused, [`ServiceHold`]
//! lets a frame wait out the service thread's short claim of that encoder instead of failing,
//! [`RailBank`] decodes PMP rail readbacks without inventing a state, and [`text_reply`] sizes the
//! OTA `sched` report.

use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// How long the encoder may sit unused before its rail votes go.
pub const VIDEO_IDLE_NS: u64 = 1_000_000_000;

/// When the resident encoder's votes were last needed. The encoder's holder writes it, the
/// service thread reads it without a claim.
pub struct VideoIdle(AtomicU64);

impl VideoIdle {
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// A job begins or its votes are gone: nothing to release until [`Self::finished`].
    pub fn disarm(&self) {
        self.0.store(0, Ordering::Release);
    }

    /// A job ended with votes still raised.
    pub fn finished(&self, now_ns: u64) {
        self.0.store(now_ns.max(1), Ordering::Release);
    }

    /// When the votes fall due. `None` while there is nothing to release.
    pub fn deadline(&self) -> Option<u64> {
        let since = self.0.load(Ordering::Acquire);
        (since != 0).then(|| since.saturating_add(VIDEO_IDLE_NS))
    }

    pub fn due(&self, now_ns: u64) -> bool {
        self.deadline().is_some_and(|at| now_ns >= at)
    }
}

/// Marks the service thread's claims of the resident encoder: odd while it may hold one.
pub struct ServiceHold(AtomicU32);

impl ServiceHold {
    pub const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    /// The service thread's side. `claim` gets the encoder or gives up at once. The mark covers
    /// the claim until `work` returned and dropped it.
    pub fn with<G>(&self, claim: impl FnOnce() -> Option<G>, work: impl FnOnce(G)) {
        self.0.fetch_add(1, Ordering::AcqRel);
        if let Some(guard) = claim() {
            work(guard);
        }
        self.0.fetch_add(1, Ordering::AcqRel);
    }

    /// A frame's side: claims the encoder, trying again while a refusal may be the service
    /// thread's doing. A refusal by another frame or by a closed device is final. `wait` returns
    /// false once the caller has waited long enough.
    pub fn enter<G>(&self, mut claim: impl FnMut() -> Option<G>, mut wait: impl FnMut() -> bool) -> Option<G> {
        loop {
            let before = self.0.load(Ordering::Acquire);
            if let Some(guard) = claim() {
                return Some(guard);
            }
            if before & 1 == 0 && self.0.load(Ordering::Acquire) == before {
                return None;
            }
            if !wait() {
                return None;
            }
        }
    }
}

/// Rail voltages in mV by state (`docs/hw-specs/apple-m4-ave-avd.md`, 9.17.4).
const DCS_MV: [u16; 6] = [595, 650, 695, 760, 810, 870];
const SOC_MV: [u16; 4] = [660, 670, 760, 790];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailId {
    Dcs,
    Soc,
    Disp,
}

impl RailId {
    const fn states(self) -> u64 {
        match self {
            Self::Dcs | Self::Disp => 6,
            Self::Soc => 4,
        }
    }
}

/// One rail readback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rail {
    /// A documented state, from a bank that has followed an acknowledged vote.
    State { state: u8, mv: Option<u16> },
    /// A documented state, from a bank that has not (yet) been seen to follow a vote.
    Unproven(u8),
    /// A documented state below an acknowledged vote: the word does not describe the rail.
    BelowVote { state: u8, vote: u8 },
    /// No documented state.
    Unknown(u64),
}

impl fmt::Display for Rail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::State { state, mv: Some(mv) } => write!(f, "{state}({mv}mV)"),
            Self::State { state, mv: None } => write!(f, "{state}"),
            Self::Unproven(state) => write!(f, "{state}?"),
            Self::BelowVote { state, vote } => write!(f, "{state}?(vote {vote})"),
            Self::Unknown(raw) => write!(f, "raw {raw:#x}?"),
        }
    }
}

/// One bank of rail readbacks (PMP's dashboard or the PMC's own page). Its words count as rail
/// states only once one of them has followed an acknowledged vote, and no longer after one
/// contradicted a vote or the documented range.
#[derive(Default)]
pub struct RailBank {
    proven: bool,
}

impl RailBank {
    /// `vote` is the floor an acknowledged vote puts under the rail, 0 without one.
    pub fn decode(&mut self, rail: RailId, raw: u64, vote: u8) -> Rail {
        if raw >= rail.states() {
            self.proven = false;
            return Rail::Unknown(raw);
        }
        let state = raw as u8;
        if state < vote {
            self.proven = false;
            return Rail::BelowVote { state, vote };
        }
        self.proven |= vote > 0;
        if !self.proven {
            return Rail::Unproven(state);
        }
        let mv = match rail {
            RailId::Dcs => DCS_MV.get(raw as usize).copied(),
            RailId::Soc => SOC_MV.get(raw as usize).copied(),
            RailId::Disp => None,
        };
        Rail::State { state, mv }
    }
}

/// Room for the OTA `sched` report with every core and counter at its widest.
pub const SCHED_REPLY_MAX: usize = 1024;

/// The text `fill` wrote into a zeroed `SCHED_REPLY_MAX` buffer, whatever length it claims.
/// `None` without memory for it.
pub fn text_reply(fill: impl FnOnce(&mut [u8]) -> usize) -> Option<Vec<u8>> {
    let mut buf = [0u8; SCHED_REPLY_MAX];
    let len = fill(&mut buf).min(buf.len());
    let mut reply = Vec::new();
    reply.try_reserve_exact(len).ok()?;
    reply.extend_from_slice(&buf[..len]);
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::super::super::apple_m0_contract::ResidentMedia;
    use super::*;
    use core::cell::Cell;

    #[test]
    fn video_votes_go_after_one_idle_second_and_never_during_a_job() {
        let idle = VideoIdle::new();
        assert!(!idle.due(u64::MAX), "no votes were raised yet");
        assert_eq!(idle.deadline(), None);
        idle.finished(5_000);
        assert_eq!(idle.deadline(), Some(5_000 + VIDEO_IDLE_NS));
        assert!(!idle.due(5_000 + VIDEO_IDLE_NS - 1));
        assert!(idle.due(5_000 + VIDEO_IDLE_NS));
        // The next job takes the votes over, however long it runs.
        idle.disarm();
        assert!(!idle.due(u64::MAX) && idle.deadline().is_none());
        idle.finished(9_000_000_000);
        assert!(!idle.due(9_500_000_000), "the second counts from the end of the job");
        assert!(!idle.due(8_000_000_000), "a clock read before the job ended");
        assert!(idle.due(10_000_000_000));
    }

    #[test]
    fn a_frame_waits_out_the_service_claim_but_not_another_frame() {
        const CTX: usize = 0x1000;
        let (device, hold) = (ResidentMedia::new(), ServiceHold::new());
        device.begin_open().unwrap().publish(CTX);
        let enter = || device.enter(CTX as u64);

        // The service thread holds the encoder: the frame retries and gets it once it is free.
        hold.0.fetch_add(1, Ordering::AcqRel);
        let mut service = enter();
        assert!(service.is_some());
        let waits = Cell::new(0);
        let frame = hold.enter(enter, || {
            waits.set(waits.get() + 1);
            if waits.get() == 3 {
                drop(service.take());
                hold.0.fetch_add(1, Ordering::AcqRel);
            }
            true
        });
        assert!(frame.is_some());
        assert_eq!(waits.get(), 3);

        // The service gives up at once against that frame, and a second frame is refused.
        hold.with(enter, |_| panic!("the frame holds the encoder"));
        assert!(hold.enter(enter, || panic!("another frame's claim is no reason to wait")).is_none());
        drop(frame);

        // A service pass that comes and goes within one attempt is waited out too.
        let first = Cell::new(true);
        let raced = hold.enter(|| {
            if !first.replace(false) { return enter(); }
            let mut refused = None;
            hold.with(enter, |_guard| refused = enter());
            refused
        }, || true);
        assert!(raced.is_some());
        drop(raced);

        // A hold that never ends does not hang the frame, and a closed device refuses it.
        hold.0.fetch_add(1, Ordering::AcqRel);
        let _stuck = enter();
        assert!(hold.enter(enter, || false).is_none());
    }

    #[test]
    fn concurrent_frames_never_lose_to_the_service_thread() {
        const CTX: usize = 0x1000;
        let (device, hold) = (ResidentMedia::new(), ServiceHold::new());
        device.begin_open().unwrap().publish(CTX);
        let voted = core::sync::atomic::AtomicBool::new(false);
        let done = core::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| while !done.load(Ordering::Acquire) {
                hold.with(|| device.enter(CTX as u64), |_guard| voted.store(false, Ordering::Relaxed));
                std::thread::yield_now();
            });
            for _ in 0..2_000 {
                let guard = hold.enter(|| device.enter(CTX as u64), || { std::thread::yield_now(); true });
                assert!(guard.is_some(), "a frame was refused");
                // Votes raised under the claim stay up until it is dropped.
                voted.store(true, Ordering::Relaxed);
                core::hint::spin_loop();
                assert!(voted.load(Ordering::Relaxed));
            }
            done.store(true, Ordering::Release);
        });
    }

    #[test]
    fn rail_readbacks_report_only_what_the_words_prove() {
        use alloc::string::ToString;
        let mut bank = RailBank::default();
        assert_eq!(bank.decode(RailId::Soc, 0, 0), Rail::Unproven(0), "a zero word is no proof of 660 mV");
        // A bank that follows an acknowledged vote is believed, also after the vote went.
        assert_eq!(bank.decode(RailId::Dcs, 5, 5), Rail::State { state: 5, mv: Some(870) });
        assert_eq!(bank.decode(RailId::Soc, 3, 3).to_string(), "3(790mV)");
        assert_eq!(bank.decode(RailId::Disp, 5, 0).to_string(), "5");
        assert_eq!(bank.decode(RailId::Soc, 0, 0).to_string(), "0(660mV)");
        // What the test machine shows: 0 under an acknowledged vote, now and then 0x25.
        assert_eq!(bank.decode(RailId::Dcs, 0, 5).to_string(), "0?(vote 5)");
        assert_eq!(bank.decode(RailId::Soc, 2, 0).to_string(), "2?", "one contradiction voids the bank");
        assert_eq!(bank.decode(RailId::Dcs, 0x25, 5).to_string(), "raw 0x25?");
        assert_eq!(bank.decode(RailId::Soc, 4, 0), Rail::Unknown(4));
        assert_eq!(bank.decode(RailId::Dcs, 1 << 32, 0), Rail::Unknown(1 << 32), "no truncation into range");
    }

    #[test]
    fn sched_reply_holds_a_full_report_and_bounds_the_length() {
        let reply = text_reply(|buf| {
            assert_eq!(buf.len(), 1024);
            buf[..700].fill(b'x');
            700
        }).unwrap();
        assert_eq!(reply, [b'x'; 700]);
        assert_eq!(text_reply(|buf| buf.len() + 1).unwrap().len(), SCHED_REPLY_MAX);
        assert!(text_reply(|_| 0).unwrap().is_empty());
    }
}
