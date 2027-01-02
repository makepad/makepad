//! Short synthesized sounds: a first sign of life from the speaker that needs no audio files.

use crate::speaker::SourceRate;

/// -40 dB of full scale: the level that the specification asks for at the first unmute.
pub const PEAK_FIRST_SOUND: u16 = 328;
/// -20 dB. The speaker's power limit is not known, so no tone gets louder.
pub const PEAK_MAX: u16 = 3277;

/// The attack of every note.
const ATTACK_MS: u32 = 8;

/// A glide from one pitch to another that swells at once and dies away to nothing.
#[derive(Clone, Copy, Debug)]
struct Note {
    from_hz: u16,
    to_hz: u16,
    ms: u16,
    /// Of every 4 parts, those that the second and third harmonic share: 0 is a pure tone.
    reed: u8,
}

const fn bell(hz: u16, ms: u16) -> Note {
    Note { from_hz: hz, to_hz: hz, ms, reed: 0 }
}

/// C6, E6, G6: small speakers carry little below.
const CHIME: [Note; 3] = [bell(1047, 140), bell(1319, 140), bell(1568, 420)];
const QUACK: [Note; 2] = [
    Note { from_hz: 720, to_hz: 430, ms: 150, reed: 2 },
    Note { from_hz: 660, to_hz: 380, ms: 210, reed: 2 },
];

/// The samples of one sound, mono. Starts and ends at zero. Give a ring what it has room for:
/// `producer.push(tone.by_ref().take(producer.free()))`.
#[derive(Clone, Debug)]
pub struct Tone {
    notes: &'static [Note],
    rate_hz: u32,
    peak: i32,
    /// Samples of the current note, and those of them already played.
    length: u32,
    position: u32,
    /// Turns, in 1/2^32.
    phase: u32,
    /// Turns per sample, and its change per sample.
    step: u32,
    glide: i32,
}

impl Tone {
    /// Three rising bells, 0.7 s. `peak` is the largest sample, at most [`PEAK_MAX`].
    pub fn chime(rate: SourceRate, peak: u16) -> Self {
        Self::new(&CHIME, rate, peak)
    }

    /// Two quacks, 0.36 s.
    pub fn quack(rate: SourceRate, peak: u16) -> Self {
        Self::new(&QUACK, rate, peak)
    }

    fn new(notes: &'static [Note], rate: SourceRate, peak: u16) -> Self {
        let peak = peak.min(PEAK_MAX).into();
        let mut tone = Self { notes, rate_hz: rate.hz(), peak, length: 0, position: 0, phase: 0, step: 0, glide: 0 };
        tone.begin_note();
        tone
    }

    fn samples(&self, note: &Note) -> u32 {
        self.rate_hz / 1000 * u32::from(note.ms)
    }

    fn begin_note(&mut self) {
        (self.length, self.position, self.phase) = (0, 0, 0);
        let Some(note) = self.notes.first() else { return };
        let step = |hz: u16| ((u64::from(hz) << 32) / u64::from(self.rate_hz)) as u32;
        let (from, to) = (step(note.from_hz), step(note.to_hz));
        self.length = self.samples(note);
        self.step = from;
        self.glide = ((i64::from(to) - i64::from(from)) / i64::from(self.length)) as i32;
    }

    /// 0 to 1 in 1/32768: a straight attack, and a decay that gets slower towards its end.
    fn envelope(&self) -> i32 {
        let attack = self.rate_hz / 1000 * ATTACK_MS;
        if self.position < attack {
            return (self.position * 32768 / attack) as i32;
        }
        let left = (self.length - 1 - self.position) * 32768 / (self.length - 1 - attack);
        (left * left >> 15) as i32
    }
}

impl Iterator for Tone {
    type Item = i16;

    fn next(&mut self) -> Option<i16> {
        let note = self.notes.first()?;
        let harmonic = |n: u32| sine(self.phase.wrapping_mul(n));
        let reed = i32::from(note.reed);
        // The weights add up to 1, so the sum stays within the sine's range.
        let wave = ((4 - reed) * 2 * harmonic(1) + reed * (harmonic(2) + harmonic(3))) / 8;
        let level = wave * self.envelope() >> 15;
        let sample = (level * self.peak / 32768) as i16;
        self.phase = self.phase.wrapping_add(self.step);
        self.step = self.step.wrapping_add_signed(self.glide);
        self.position += 1;
        if self.position == self.length {
            self.notes = &self.notes[1..];
            self.begin_note();
        }
        Some(sample)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let total: u32 = self.notes.iter().map(|note| self.samples(note)).sum();
        let left = (total - self.position) as usize;
        (left, Some(left))
    }
}

impl ExactSizeIterator for Tone {}

/// The sine of a phase in 1/2^32 turns, to 32767. Bhaskara's approximation, within 0.2 %.
fn sine(phase: u32) -> i32 {
    // Within a half turn: 0 to 32767.
    let x = phase >> 16 & 0x7fff;
    let hump = x * (32768 - x) >> 15;
    let value = ((hump << 17) / (40960 - hump)).min(32767) as i32;
    if phase >> 31 == 0 { value } else { -value }
}
