//! Sound and pictures, as far as this robot's drivers go.

use rk3566_audio::{Consumer, Producer, FRAME_SAMPLES};

/// 16 kHz mono both ways: the driver mixes the two microphones, and its speaker path is mono.
pub trait AudioStream {
    /// Fills `out` with the oldest 20 ms, or leaves it alone if there is less.
    fn read_mic(&mut self, out: &mut [i16; FRAME_SAMPLES]) -> bool;
    /// Forgets what nobody listened to.
    fn discard_mic(&mut self);
    fn has_mic(&self) -> bool {
        false
    }
    /// Opens the microphone or closes it. It is closed at first.
    fn set_listening(&mut self, _on: bool) {}
    fn has_speaker(&self) -> bool;
    /// Returns how many samples it took. It never waits for room.
    fn play(&mut self, samples: &[i16]) -> usize;
    /// Fades out and forgets what was played into it so far. What comes after that plays.
    fn hush_speaker(&mut self) {}
}

pub struct NoAudio;
impl AudioStream for NoAudio {
    fn read_mic(&mut self, _: &mut [i16; FRAME_SAMPLES]) -> bool {
        false
    }
    fn discard_mic(&mut self) {}
    fn has_speaker(&self) -> bool {
        false
    }
    fn play(&mut self, _: &[i16]) -> usize {
        0
    }
}

/// The ends of the audio driver's rings.
pub struct RingAudio<'a, const M: usize, const S: usize> {
    pub mic: Option<Consumer<'a, M>>,
    pub speaker: Option<Producer<'a, S>>,
}
impl<const M: usize, const S: usize> AudioStream for RingAudio<'_, M, S> {
    fn read_mic(&mut self, out: &mut [i16; FRAME_SAMPLES]) -> bool {
        self.mic.as_mut().is_some_and(|mic| mic.read_exact(FRAME_SAMPLES, |i, sample| out[i] = sample))
    }
    fn discard_mic(&mut self) {
        if let Some(mic) = &mut self.mic {
            mic.skip_to_latest(0);
        }
    }
    fn has_mic(&self) -> bool {
        self.mic.is_some()
    }
    fn has_speaker(&self) -> bool {
        self.speaker.is_some()
    }
    fn play(&mut self, samples: &[i16]) -> usize {
        self.speaker.as_mut().map_or(0, |speaker| speaker.push(samples.iter().copied()))
    }
    fn hush_speaker(&mut self) {
        if let Some(speaker) = &mut self.speaker {
            speaker.flush();
        }
    }
}

/// A camera that keeps one picture still while it is read.
pub trait CameraStream {
    fn is_there(&self) -> bool;
    /// Keeps the newest picture until `release`, and returns its width and height.
    fn hold(&mut self) -> Option<[u16; 2]>;
    /// Copies bytes of the held picture from `at` on: three a pixel, red first, rows packed.
    fn read(&mut self, at: usize, out: &mut [u8]);
    fn release(&mut self);
}

/// The camera driver does not hand out pictures yet.
pub struct NoCamera;
impl CameraStream for NoCamera {
    fn is_there(&self) -> bool {
        false
    }
    fn hold(&mut self) -> Option<[u16; 2]> {
        None
    }
    fn read(&mut self, _: usize, _: &mut [u8]) {}
    fn release(&mut self) {}
}

/// One encoded picture: an access unit in Annex B form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct H264Meta {
    pub width: u16,
    pub height: u16,
    /// How many bytes it has.
    pub len: usize,
    /// On the duck's own clock.
    pub pts_ms: u32,
    /// It needs no picture before it, and begins with its SPS and PPS.
    pub keyframe: bool,
}
const _: () = assert!(size_of::<H264Meta>() <= 24 && !core::mem::needs_drop::<H264Meta>());

/// An encoder that keeps one picture still while it is read.
pub trait H264Stream {
    fn is_there(&self) -> bool;
    /// Keeps the next picture until `release`. Each but a key frame builds on the one handed out before it, so a
    /// stream that had to leave one out goes on with a key frame.
    fn hold(&mut self) -> Option<H264Meta>;
    /// Copies bytes of the held picture from `offset` on.
    fn read(&self, offset: usize, out: &mut [u8]);
    fn release(&mut self);
    /// The next picture to be encoded is to be a key frame.
    fn request_keyframe(&mut self);
}

/// For a board whose encoder does not run.
pub struct NoH264;
impl H264Stream for NoH264 {
    fn is_there(&self) -> bool {
        false
    }
    fn hold(&mut self) -> Option<H264Meta> {
        None
    }
    fn read(&self, _: usize, _: &mut [u8]) {}
    fn release(&mut self) {}
    fn request_keyframe(&mut self) {}
}

const TAPS: usize = 24;
/// A 48 kHz low pass, flat to 5 kHz and 58 dB down from 9 kHz on: a windowed sinc (Kaiser, 5.65; -6 dB
/// at 6.9 kHz) of 48 taps, of which each output needs every other one. Each half sums to 1 << 15.
const LOW_PASS: [[i32; TAPS]; 2] = [
    [13, 30, -114, -22, 382, -225, -777, 1062, 1004, -3184, -111, 13441, 18184, 6265, -3362, -1054, 1710, -68, -734, 248, 215, -141, -28, 34],
    [34, -28, -141, 215, 248, -734, -68, 1710, -1054, -3362, 6265, 18184, 13441, -111, -3184, 1004, 1062, -777, -225, 382, -22, -114, 30, 13],
];

/// 24 kHz, the link's rate for the speaker, to the driver's 16 kHz: two samples for every three.
#[derive(Clone, Copy, Debug, Default)]
pub struct Resampler {
    /// The last samples, in a ring.
    history: [i16; TAPS],
    newest: usize,
    /// Which of three inputs comes next.
    turn: u8,
}

impl Resampler {
    pub fn push(&mut self, sample: i16) -> Option<i16> {
        self.newest = (self.newest + 1) % TAPS;
        self.history[self.newest] = sample;
        let turn = self.turn;
        self.turn = (turn + 1) % 3;
        let taps = LOW_PASS.get(usize::from(turn))?;
        let (after, before) = self.history.split_at(self.newest + 1);
        let backwards = after.iter().rev().chain(before.iter().rev());
        let sum: i32 = taps.iter().zip(backwards).map(|(tap, sample)| tap * i32::from(*sample)).sum();
        Some(((sum + (1 << 14)) >> 15).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16)
    }
}
