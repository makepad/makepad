//! What passes between the two cores, in atomics: commands one way, the state the other.
//!
//! A stop is a count beside the commands. The motion core counts every stop that it carries out, and
//! reports a count once every servo has confirmed that its torque is off. Each command carries the
//! count last reported, and the motion core takes only those that carry its present one. So an `Init`
//! ends a stop only if it was sent after that stop was seen to have worked.

use crate::face_reflex::{self as sight, REFLEX_FRAME, SIGHT_WORDS};
use ::face_reflex::Observation;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use duck_ctl::wire::{kind, Message, SkillRequest, STATE_FRAME};
use duck_ctl::SERVOS;
use makepad_os_core::handoff::{Mailbox, Publisher, RingReader, RingWriter, Subscriber, WordRing};

/// Commands that may wait for the next step. A driver sends a few in one.
pub const COMMANDS: usize = 64;
const COMMAND_WORDS: usize = 8;
const STATE_WORDS: usize = STATE_FRAME.div_ceil(4);
const REFLEX_WORDS: usize = REFLEX_FRAME.div_ceil(4);
const SNAPSHOT_WORDS: usize = STATE_WORDS + REFLEX_WORDS + 5 + SERVOS;
/// The first kind of message to the duck: refusals are kept as one bit for each from here on.
pub(crate) const FIRST_COMMAND: u8 = kind::INIT;

/// Lives as long as both cores run: a static or a leaked box.
#[derive(Default)]
pub struct Bridge {
    commands: WordRing<COMMAND_WORDS, COMMANDS>,
    newest: Mailbox<SNAPSHOT_WORDS>,
    stops: AtomicU32,
    /// See [`MotionEnd::settle`].
    settled: AtomicU64,
    refused: AtomicU32,
    sight: Mailbox<SIGHT_WORDS>,
    /// How fast the head turns, an `f32` in rad/s.
    head_speed: AtomicU32,
}

impl Bridge {
    pub const fn new() -> Self {
        Self {
            commands: WordRing::new(), newest: Mailbox::new(), stops: AtomicU32::new(0), settled: AtomicU64::new(0),
            refused: AtomicU32::new(0), sight: Mailbox::new(), head_speed: AtomicU32::new(0),
        }
    }

    /// Its two ends, and a third in the motion core's, see [`MotionEnd::take_eyes`]. The exclusive borrow makes them
    /// the only ones.
    pub fn split(&mut self) -> (IoEnd<'_>, MotionEnd<'_>) {
        (*self.stops.get_mut(), *self.settled.get_mut(), *self.refused.get_mut()) = (0, 0, 0);
        let ((commands, waiting), (publisher, newest)) = (self.commands.split(), self.newest.split());
        let (stops, settled, refused, head_speed) = (&self.stops, &self.settled, &self.refused, &self.head_speed);
        let (show, sight) = self.sight.split();
        let eyes = Some(Eyes { show, head_speed });
        (IoEnd { commands, newest, stop_seen: 0, stops, refused }, MotionEnd { waiting, publisher, stops, settled, refused, sight, head_speed, eyes })
    }
}

/// The bit of a refused message, 0 for one that does not go to the duck.
pub(crate) fn refusal_bit(kind: u8) -> u32 {
    1u32.checked_shl(u32::from(kind.wrapping_sub(FIRST_COMMAND))).unwrap_or(0)
}

/// A command and when it came.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Command {
    pub message: Message<'static>,
    pub at_us: u64,
    /// The newest stop that its sender knew to have worked.
    pub stop_seen: u32,
}

fn to_words(message: &Message, at_us: u64, stop_seen: u32) -> Option<[u32; COMMAND_WORDS]> {
    let mut words = [u32::from(message.kind()), at_us as u32, (at_us >> 32) as u32, stop_seen, 0, 0, 0, 0];
    let values: &[f32] = match message {
        Message::Init | Message::Enable | Message::Relax | Message::WakeScan => &[],
        Message::Drive(v) | Message::BodyPose(v) => v,
        Message::Head(v) => v,
        Message::Beak(open) => core::slice::from_ref(open),
        Message::Skill(skill) => {
            words[4] = *skill as u32;
            &[]
        }
        _ => return None,
    };
    words[4..].iter_mut().zip(values).for_each(|(word, value)| *word = value.to_bits());
    Some(words)
}

fn from_words(words: &[u32; COMMAND_WORDS]) -> Option<Command> {
    let [kind, at, at_high, stop_seen, a, b, c, d] = *words;
    let [x, y, z, w] = [a, b, c, d].map(f32::from_bits);
    let message = match kind as u8 {
        kind::INIT => Message::Init,
        kind::ENABLE => Message::Enable,
        kind::RELAX => Message::Relax,
        kind::WAKE_SCAN => Message::WakeScan,
        kind::DRIVE => Message::Drive([x, y, z]),
        kind::BODY_POSE => Message::BodyPose([x, y, z]),
        kind::HEAD => Message::Head([x, y, z, w]),
        kind::BEAK => Message::Beak(x),
        kind::SKILL => Message::Skill(*SkillRequest::ALL.get(a as usize)?),
        _ => return None,
    };
    Some(Command { message, at_us: u64::from(at) | u64::from(at_high) << 32, stop_seen })
}

/// The duck after one step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Snapshot {
    /// The [`Message::State`] frame as it goes on the wire.
    pub state: [u8; STATE_FRAME],
    /// The [`Message::FaceReflex`] frame, the same.
    pub reflex: [u8; REFLEX_FRAME],
    pub at_us: u64,
    /// The newest stop, counted by the motion core, after which every servo confirmed its torque off.
    pub stop_seen: u32,
    /// The supply that each servo measures at its input, `None` for one that did not answer.
    pub volts: [Option<f32>; SERVOS],
    pub soc_temp_mc: Option<i32>,
}

impl Snapshot {
    fn to_words(&self) -> [u32; SNAPSHOT_WORDS] {
        let mut words = [0; SNAPSHOT_WORDS];
        let (state, rest) = words.split_at_mut(STATE_WORDS);
        let (reflex, rest) = rest.split_at_mut(REFLEX_WORDS);
        for (word, bytes) in state.iter_mut().zip(self.state.chunks(4)).chain(reflex.iter_mut().zip(self.reflex.chunks(4))) {
            let mut whole = [0; 4];
            whole[..bytes.len()].copy_from_slice(bytes);
            *word = u32::from_le_bytes(whole);
        }
        rest[..5].copy_from_slice(&[
            self.at_us as u32, (self.at_us >> 32) as u32, u32::from(self.soc_temp_mc.is_some()), self.soc_temp_mc.unwrap_or(0) as u32,
            self.stop_seen,
        ]);
        rest[5..].iter_mut().zip(&self.volts).for_each(|(word, volts)| *word = volts.unwrap_or(f32::NAN).to_bits());
        words
    }

    fn from_words(words: &[u32; SNAPSHOT_WORDS]) -> Self {
        let (mut state, mut reflex) = ([0; STATE_FRAME], [0; REFLEX_FRAME]);
        for (bytes, word) in state.chunks_mut(4).zip(words).chain(reflex.chunks_mut(4).zip(&words[STATE_WORDS..])) {
            bytes.copy_from_slice(&word.to_le_bytes()[..bytes.len()]);
        }
        let rest = &words[STATE_WORDS + REFLEX_WORDS..];
        Self {
            state,
            reflex,
            at_us: u64::from(rest[0]) | u64::from(rest[1]) << 32,
            volts: core::array::from_fn(|i| Some(f32::from_bits(rest[5 + i])).filter(|volts| volts.is_finite())),
            soc_temp_mc: (rest[2] != 0).then_some(rest[3] as i32),
            stop_seen: rest[4],
        }
    }
}

/// Core 0's end.
pub struct IoEnd<'a> {
    commands: RingWriter<'a, COMMAND_WORDS, COMMANDS>,
    newest: Subscriber<'a, SNAPSHOT_WORDS>,
    stop_seen: u32,
    stops: &'a AtomicU32,
    refused: &'a AtomicU32,
}

impl IoEnd<'_> {
    /// Stops the duck in its next step, whatever else waits. Needs no room.
    pub fn stop(&self) {
        self.stops.fetch_add(1, Ordering::Release);
    }

    /// False for a message that is no command for the joints, or without room.
    pub fn send(&mut self, now_us: u64, message: &Message) -> bool {
        to_words(message, now_us, self.stop_seen).is_some_and(|words| self.commands.push(&words))
    }

    /// The newest state, once.
    pub fn take(&mut self) -> Option<Snapshot> {
        let snapshot = Snapshot::from_words(&self.newest.take()?);
        self.stop_seen = snapshot.stop_seen;
        Some(snapshot)
    }

    /// The kinds refused since the last call, as [`refusal_bit`]s.
    pub(crate) fn take_refused(&self) -> u32 {
        // Read first: most calls find nothing, and a swap takes the cache line from the other core.
        if self.refused.load(Ordering::Relaxed) == 0 { 0 } else { self.refused.swap(0, Ordering::Relaxed) }
    }
}

/// Stops the duck for somebody who has neither end, such as whoever is about to reset the board.
#[derive(Clone, Copy)]
pub struct Stopper<'a> {
    stops: &'a AtomicU32,
    settled: &'a AtomicU64,
}

impl Stopper<'_> {
    /// As [`IoEnd::stop`].
    pub fn stop(&self) {
        self.stops.fetch_add(1, Ordering::Release);
    }

    /// The motion core has carried out every stop so far, every servo confirmed that its torque is off, and
    /// none is to get it. That lasts until a driver who has seen it sends a command.
    pub fn is_off(&self) -> bool {
        self.settled.load(Ordering::Acquire) == settled(self.stops.load(Ordering::Acquire), true)
    }
}

/// How many stops were carried out, and whether the torque is off since.
fn settled(stops: u32, off: bool) -> u64 {
    u64::from(stops) << 1 | u64::from(off)
}

/// The end of whoever looks at the camera's pictures, on a thread that may be slow.
pub struct Eyes<'a> {
    show: Publisher<'a, SIGHT_WORDS>,
    head_speed: &'a AtomicU32,
}

impl Eyes<'_> {
    /// How fast the head turned in the motion core's last step, in rad/s: a picture taken meanwhile is blurred.
    pub fn head_rad_s(&self) -> f32 {
        f32::from_bits(self.head_speed.load(Ordering::Relaxed))
    }

    /// The motion core acts on the newest one in its next step.
    pub fn show(&mut self, seen: &Observation) {
        self.show.publish(&sight::to_words(seen));
    }
}

/// Core 1's end.
pub struct MotionEnd<'a> {
    waiting: RingReader<'a, COMMAND_WORDS, COMMANDS>,
    publisher: Publisher<'a, SNAPSHOT_WORDS>,
    stops: &'a AtomicU32,
    settled: &'a AtomicU64,
    refused: &'a AtomicU32,
    sight: Subscriber<'a, SIGHT_WORDS>,
    head_speed: &'a AtomicU32,
    eyes: Option<Eyes<'a>>,
}

impl<'a> MotionEnd<'a> {
    /// For a [`crate::Watcher`], once. A duck whose eyes nobody takes never moves its head by itself.
    pub fn take_eyes(&mut self) -> Option<Eyes<'a>> {
        self.eyes.take()
    }

    pub fn stopper(&self) -> Stopper<'a> {
        Stopper { stops: self.stops, settled: self.settled }
    }

    /// Tells at the end of a step that the first `stops` stops were carried out, and whether nothing pushes.
    pub(crate) fn settle(&self, stops: u32, off: bool) {
        self.settled.store(settled(stops, off), Ordering::Release);
    }

    /// How many stops there were. Read it after [`Self::pop`]: it is then no older than the command.
    pub(crate) fn stops(&self) -> u32 {
        self.stops.load(Ordering::Acquire)
    }

    pub(crate) fn pop(&mut self) -> Option<Command> {
        self.waiting.pop().and_then(|words| from_words(&words))
    }

    /// The newest sight, once.
    pub(crate) fn take_sight(&mut self) -> Option<Observation> {
        self.sight.take().map(|words| sight::from_words(&words))
    }

    pub(crate) fn tell_head_speed(&self, rad_s: f32) {
        self.head_speed.store(rad_s.to_bits(), Ordering::Relaxed);
    }

    pub(crate) fn refuse(&self, kind: u8) {
        self.refused.fetch_or(refusal_bit(kind), Ordering::Relaxed);
    }

    pub(crate) fn publish(&mut self, snapshot: &Snapshot) {
        self.publisher.publish(&snapshot.to_words());
    }
}
