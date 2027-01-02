//! What the audio thread, the watchdog and any reader share: atomics only, so none of them can
//! hold up another.

use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::profile::{Deadlines, SpeakerProfile};
use super::{Fault, State};

/// No time a clock gives: the watchdog has never checked.
const NEVER: u64 = u64::MAX;

/// Attempts at a consistent snapshot before the reader is told to come back.
const SNAPSHOT_TRIES: usize = 4;

/// The meeting point of one set of speakers. Can be a `static`.
pub struct Shared<const N: usize> {
    /// A [`Protector`](super::Protector) is attached: the seqlock has one writer.
    attached: AtomicBool,
    /// 0, or the first [`Fault`] since the last restart plus 1.
    trip: AtomicU32,
    state: AtomicU32,
    /// The audio thread's latest block.
    beat_ns: AtomicU64,
    /// When the latest block with telemetry was played.
    sensed_ns: AtomicU64,
    watchdog_ns: AtomicU64,
    /// Odd while the snapshot is being written.
    sequence: AtomicU32,
    snapshot: SnapshotWords<N>,
}

struct SnapshotWords<const N: usize> {
    state: AtomicU32,
    cause: AtomicU32,
    gain: AtomicU32,
    blocks: AtomicU64,
    at_ns: AtomicU64,
    coil_celsius: [AtomicU32; N],
}

/// One consistent view of the protection, for meters and logs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Snapshot<const N: usize> {
    pub state: State,
    pub cause: Option<Fault>,
    pub gain: f32,
    /// Blocks played so far.
    pub blocks: u64,
    pub at_ns: u64,
    /// The model's coil temperatures.
    pub coil_celsius: [f32; N],
}

impl<const N: usize> Shared<N> {
    pub const fn new() -> Self {
        Self {
            attached: AtomicBool::new(false),
            trip: AtomicU32::new(0),
            state: AtomicU32::new(State::Muted as u32),
            beat_ns: AtomicU64::new(0),
            sensed_ns: AtomicU64::new(0),
            watchdog_ns: AtomicU64::new(NEVER),
            sequence: AtomicU32::new(0),
            snapshot: SnapshotWords {
                state: AtomicU32::new(State::Muted as u32),
                cause: AtomicU32::new(0),
                gain: AtomicU32::new(0),
                blocks: AtomicU64::new(0),
                at_ns: AtomicU64::new(0),
                coil_celsius: [const { AtomicU32::new(0) }; N],
            },
        }
    }

    /// Reports a fault from any thread or interrupt. The watchdog's next check mutes the
    /// amplifiers and the audio thread's next block is silent. Returns the cause that stands:
    /// the first one since the last restart.
    pub fn trip(&self, fault: Fault) -> Fault {
        let code = fault_code(Some(fault));
        match self.trip.compare_exchange(0, code, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => fault,
            Err(first) => fault_from(first).unwrap_or(fault),
        }
    }

    pub fn tripped(&self) -> Option<Fault> {
        fault_from(self.trip.load(Ordering::Acquire))
    }

    /// The latest snapshot, or `None` when the audio thread kept writing: use the previous one.
    pub fn snapshot(&self) -> Option<Snapshot<N>> {
        for _ in 0..SNAPSHOT_TRIES {
            let before = self.sequence.load(Ordering::Acquire);
            if before % 2 != 0 {
                continue;
            }
            let words = &self.snapshot;
            let snapshot = Snapshot {
                state: state_from(words.state.load(Ordering::Relaxed)),
                cause: fault_from(words.cause.load(Ordering::Relaxed)),
                gain: f32::from_bits(words.gain.load(Ordering::Relaxed)),
                blocks: words.blocks.load(Ordering::Relaxed),
                at_ns: words.at_ns.load(Ordering::Relaxed),
                coil_celsius: core::array::from_fn(|ch| f32::from_bits(words.coil_celsius[ch].load(Ordering::Relaxed))),
            };
            fence(Ordering::Acquire);
            if self.sequence.load(Ordering::Relaxed) == before {
                return Some(snapshot);
            }
        }
        None
    }

    /// The watchdog for speakers with this profile.
    pub fn watchdog(&self, profile: &SpeakerProfile<N>) -> Watchdog<'_, N> {
        Watchdog { shared: self, deadlines: profile.deadlines }
    }

    pub(super) fn attach(&self) -> bool {
        self.attached.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).is_ok()
    }

    pub(super) fn detach(&self) {
        self.attached.store(false, Ordering::Release);
    }

    pub(super) fn clear_trip(&self) {
        self.trip.store(0, Ordering::Release);
    }

    pub(super) fn beat(&self, now_ns: u64, sensed_ns: u64) {
        self.beat_ns.store(now_ns, Ordering::Relaxed);
        self.sensed_ns.store(sensed_ns, Ordering::Relaxed);
    }

    pub(super) fn watchdog_seen(&self, now_ns: u64, deadline_ns: u64) -> bool {
        let seen_ns = self.watchdog_ns.load(Ordering::Acquire);
        seen_ns != NEVER && seen_ns.abs_diff(now_ns) <= deadline_ns
    }

    /// Called only by the attached protector. Its `state` store makes the beats of a start
    /// visible to a watchdog that sees the new state.
    pub(super) fn publish(&self, snapshot: &Snapshot<N>) {
        self.state.store(snapshot.state as u32, Ordering::Release);
        let sequence = self.sequence.load(Ordering::Relaxed);
        self.sequence.store(sequence.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        let words = &self.snapshot;
        words.state.store(snapshot.state as u32, Ordering::Relaxed);
        words.cause.store(fault_code(snapshot.cause), Ordering::Relaxed);
        words.gain.store(snapshot.gain.to_bits(), Ordering::Relaxed);
        words.blocks.store(snapshot.blocks, Ordering::Relaxed);
        words.at_ns.store(snapshot.at_ns, Ordering::Relaxed);
        for (word, celsius) in words.coil_celsius.iter().zip(&snapshot.coil_celsius) {
            word.store(celsius.to_bits(), Ordering::Relaxed);
        }
        self.sequence.store(sequence.wrapping_add(2), Ordering::Release);
    }
}

/// What the amplifier control bus must do now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Verdict {
    /// Mute every amplifier in hardware.
    Mute,
    /// The amplifiers may be unmuted until the next check.
    Allow,
}

/// Runs outside the audio thread, on the thread that owns the amplifier control bus. Check at
/// least every [`Deadlines::service_ns`]: the audio thread latches when the checks stop.
pub struct Watchdog<'a, const N: usize> {
    shared: &'a Shared<N>,
    deadlines: Deadlines,
}

impl<const N: usize> Watchdog<'_, N> {
    pub fn check(&self, now_ns: u64) -> Verdict {
        let shared = self.shared;
        shared.watchdog_ns.store(now_ns, Ordering::Release);
        let running = state_from(shared.state.load(Ordering::Acquire)).is_running();
        if !running || shared.tripped().is_some() {
            return Verdict::Mute;
        }
        // A difference in either direction: a time far ahead would otherwise never expire.
        let late = |time: &AtomicU64, deadline| time.load(Ordering::Relaxed).abs_diff(now_ns) > deadline;
        if late(&shared.beat_ns, self.deadlines.service_ns) {
            shared.trip(Fault::ServiceLate);
            return Verdict::Mute;
        }
        if late(&shared.sensed_ns, self.deadlines.telemetry_ns) {
            shared.trip(Fault::TelemetryLate);
            return Verdict::Mute;
        }
        Verdict::Allow
    }
}

fn fault_code(fault: Option<Fault>) -> u32 {
    fault.map_or(0, |fault| fault as u32 + 1)
}

fn fault_from(code: u32) -> Option<Fault> {
    Fault::ALL.get((code as usize).checked_sub(1)?).copied()
}

/// An unknown code is a latch, never a running state.
fn state_from(code: u32) -> State {
    State::ALL.get(code as usize).copied().unwrap_or(State::Latched)
}
