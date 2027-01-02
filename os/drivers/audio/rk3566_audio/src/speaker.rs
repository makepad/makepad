//! The speaker's sample path: jitter buffer, 16 or 48 kHz to 48 kHz, and the gain ramp that keeps every start,
//! stop and gap free of clicks. [`crate::I2sController`] feeds the FIFO from it; a DMA buffer can be
//! filled with [`SpeakerPath::render`] in the same way.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::dsp::interpolate3;
use crate::i2s::SAMPLE_RATE_HZ;
use crate::ring::Consumer;

/// Steps of the gain ramp, one per 48 kHz frame: 5.3 ms from silence to full level.
pub const RAMP_STEPS: u16 = 256;
/// How long speech collects before it plays: one 20 ms frame and 10 ms of jitter.
pub const DEFAULT_PREBUFFER: usize = 480;

/// The rate of the samples in the ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceRate {
    /// Speech from the link, interpolated.
    Hz16000,
    /// Played sample for sample.
    Hz48000,
}

impl SourceRate {
    pub const fn hz(self) -> u32 {
        SAMPLE_RATE_HZ / self.frames_per_sample() as u32
    }

    /// Output frames for each sample of the ring.
    const fn frames_per_sample(self) -> u8 {
        match self {
            Self::Hz16000 => 3,
            Self::Hz48000 => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Feed {
    /// Nothing plays. Counts the source's sample periods since speech began to arrive.
    Collecting { waited: usize },
    Playing,
}

/// Starts muted. Muted speech is consumed and dropped, so unmuting never plays old words.
pub struct SpeakerPath<'a, const N: usize> {
    source: Consumer<'a, N>,
    active: &'a AtomicBool,
    rate: SourceRate,
    prebuffer: usize,
    feed: Feed,
    from: i16,
    to: i16,
    /// Output frames since `from`, a third of the way to `to` each at 16 kHz.
    phase: u8,
    gain: u16,
    muted: bool,
    /// Silent without taking samples, or on the way there.
    held: bool,
    /// What is queued ahead of this place is not to play any more.
    flush_to: Option<u32>,
    /// Of the samples queued when the mute began, those that may still play while it fades.
    fading: usize,
    starved: u32,
}

impl<'a, const N: usize> SpeakerPath<'a, N> {
    /// For a ring at 16 kHz. `active` is true while anything but silence comes out, for [`crate::AudioDuplexFramer`].
    /// Playback begins once `prebuffer` samples are queued, or that long after the first arrived.
    pub fn new(source: Consumer<'a, N>, active: &'a AtomicBool, prebuffer: usize) -> Self {
        Self::with_rate(source, active, prebuffer, SourceRate::Hz16000)
    }

    /// [`Self::new`] for a ring at `rate`. `prebuffer` counts samples at that rate.
    pub fn with_rate(source: Consumer<'a, N>, active: &'a AtomicBool, prebuffer: usize, rate: SourceRate) -> Self {
        active.store(false, Ordering::Relaxed);
        Self {
            source,
            active,
            rate,
            prebuffer: prebuffer.clamp(1, N),
            feed: Feed::Collecting { waited: 0 },
            from: 0,
            to: 0,
            phase: 0,
            gain: 0,
            muted: true,
            held: false,
            flush_to: None,
            fading: 0,
            starved: 0,
        }
    }

    /// Ramps to silence or back over [`RAMP_STEPS`] frames. Speech that arrives during a mute
    /// never plays, however short the mute is: its end drops all that is queued.
    pub fn set_muted(&mut self, muted: bool) {
        if muted && !self.muted {
            self.fading = self.source.len();
        } else if self.muted && !muted {
            self.drop_queued();
        }
        self.muted = muted;
    }

    /// Ramps to silence like a mute, but from then on what is queued waits for [`Self::release`]: for an output
    /// that takes its time to open.
    pub fn hold(&mut self) {
        self.held = true;
    }

    /// Ends a hold and a mute, and plays what is queued.
    pub fn release(&mut self) {
        (self.held, self.muted) = (false, false);
    }

    /// Whether anything waits to be played. What the producer has flushed does not.
    pub fn has_queued(&mut self) -> bool {
        self.take_flush();
        self.source.len() > self.flush_to.map_or(0, |place| self.source.len_until(place))
    }

    /// Only zeros come out until a mute or a hold ends, or speech arrives.
    pub fn is_silent(&self) -> bool {
        self.gain == 0 && (self.muted || self.held || self.feed != Feed::Playing)
    }

    /// Silent, and nothing waits to be played.
    pub fn is_finished(&self) -> bool {
        self.is_silent() && self.source.is_empty()
    }

    /// At most this many more output frames until [`Self::is_finished`], if nothing else arrives.
    pub(crate) fn frames_left(&self) -> usize {
        // The queue, the longest wait before it starts, the two samples in hand, and the fade.
        (self.source.len() + self.prebuffer + 2) * usize::from(self.rate.frames_per_sample()) + usize::from(RAMP_STEPS)
    }

    /// Takes the level to silence at once, for an output that has broken off already. What plays next
    /// ramps up from there.
    pub fn cut(&mut self) {
        self.gain = 0;
        self.active.store(false, Ordering::Relaxed);
    }

    /// Forgets all that is queued. Only for a path that is silent: it would click.
    pub fn drop_queued(&mut self) {
        // Ahead of the skip, which then covers it. A later flush may take back later samples.
        self.source.take_flush();
        self.flush_to = None;
        self.source.skip_to_latest(0);
        self.feed = Feed::Collecting { waited: 0 };
    }

    /// Forgets what was queued before `is_over` was asked and said so. What arrives after that stays.
    /// Only for a path that is silent.
    pub fn drop_queued_if(&mut self, is_over: impl FnOnce() -> bool) {
        let place = self.source.end();
        if is_over() {
            self.source.skip_until(place);
            self.feed = Feed::Collecting { waited: 0 };
        }
    }

    /// How often speech ran out while it played, not counting while muted. The end of an utterance counts too.
    pub fn starved(&self) -> u32 {
        self.starved
    }

    /// Fills `out` with stereo frames, left in the low half, the same sample on both sides.
    pub fn render(&mut self, out: &mut [u32]) {
        let mut frames = out.iter_mut();
        self.render_each(frames.len(), |frame| {
            if let Some(slot) = frames.next() {
                *slot = frame;
            }
        });
    }

    /// Produces `count` frames one by one.
    pub(crate) fn render_each(&mut self, count: usize, mut sink: impl FnMut(u32)) {
        self.take_flush();
        let mut audible = false;
        for _ in 0..count {
            let sample = self.next_sample();
            audible |= self.gain != 0;
            sink(u32::from(sample as u16) * 0x1_0001);
        }
        if count != 0 {
            self.active.store(audible, Ordering::Relaxed);
        }
    }

    /// Takes note of a flush. A silent path has nothing to fade, and makes room for the producer at once.
    fn take_flush(&mut self) {
        if let Some(place) = self.source.take_flush() {
            self.flush_to = Some(place);
        }
        if self.is_silent() {
            self.finish_flush();
        }
    }

    fn finish_flush(&mut self) {
        if let Some(place) = self.flush_to.take() {
            self.source.skip_until(place);
            self.feed = Feed::Collecting { waited: 0 };
        }
    }

    fn next_sample(&mut self) -> i16 {
        if self.held && self.gain == 0 {
            return 0;
        }
        if self.phase == self.rate.frames_per_sample() {
            self.phase = 0;
            self.from = self.to;
            self.to = self.next_source_sample();
        }
        let level = i32::from(interpolate3(self.from, self.to, self.phase));
        self.phase += 1;
        let open = !self.muted && !self.held && self.flush_to.is_none() && self.feed == Feed::Playing;
        self.gain = if open { (self.gain + 1).min(RAMP_STEPS) } else { self.gain.saturating_sub(1) };
        (level * i32::from(self.gain) / i32::from(RAMP_STEPS)) as i16
    }

    /// The next sample of the source. Without speech it holds the last one while the gain falls, then 0.
    fn next_source_sample(&mut self) -> i16 {
        if let Some(place) = self.flush_to {
            if self.gain == 0 || self.feed != Feed::Playing {
                self.finish_flush();
            } else if self.source.len_until(place) == 0 {
                // What comes now belongs to the next word, and waits for the end of the fade.
                return self.to;
            }
        }
        if self.muted && (self.gain == 0 || self.fading == 0 || self.feed != Feed::Playing) {
            self.drop_queued();
        } else if let Feed::Collecting { waited } = &mut self.feed {
            let queued = self.source.len();
            *waited = if queued == 0 { 0 } else { *waited + 1 };
            if queued >= self.prebuffer || *waited >= self.prebuffer {
                self.feed = Feed::Playing;
            }
        }
        if self.feed == Feed::Playing {
            if let Some(sample) = self.source.pop() {
                self.fading = self.fading.saturating_sub(1);
                return sample;
            }
            self.starved = self.starved.wrapping_add(1);
            self.feed = Feed::Collecting { waited: 0 };
        }
        if self.gain == 0 { 0 } else { self.to }
    }
}
