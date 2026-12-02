//! Short synthesized sounds mixed into a planar device buffer.

use crate::spsc::{spsc_ring, SpscConsumer, SpscProducer};
use std::f64::consts::TAU;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

pub const CUE_QUEUE: usize = 8;
pub const CUE_VOICES: usize = 4;
pub const CUE_NOTES: usize = 4;
const MIN_ATTACK_MS: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CueWave {
    Sine,
    Triangle,
    /// Two-operator FM. The modulator's depth follows the note envelope.
    Fm { ratio: f32, index: f32 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CueNote {
    pub start_ms: u16,
    pub len_ms: u16,
    pub hz: f32,
    /// Final frequency of an exponential glide. Equal to `hz` for a steady tone.
    pub hz_end: f32,
    pub gain: f32,
    pub attack_ms: u8,
    /// Time constant of the exponential fall after the attack.
    pub decay_ms: u16,
    pub wave: CueWave,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CuePatch {
    pub notes: [CueNote; CUE_NOTES],
    pub count: u8,
}

impl CuePatch {
    pub const fn len_ms(&self) -> u32 {
        let mut end = 0;
        let mut i = 0;
        while i < self.count as usize && i < CUE_NOTES {
            let note = self.notes[i];
            let note_end = note.start_ms as u32 + note.len_ms as u32;
            if note_end > end { end = note_end; }
            i += 1;
        }
        end
    }
}

const fn tone(start_ms: u16, len_ms: u16, hz: f32, decay_ms: u16, gain: f32) -> CueNote {
    CueNote { start_ms, len_ms, hz, hz_end: hz, gain, attack_ms: 3, decay_ms, wave: CueWave::Sine }
}

const fn patch(notes: &[CueNote]) -> CuePatch {
    let mut result = CuePatch { notes: [tone(0, 0, 0.0, 0, 0.0); CUE_NOTES], count: notes.len() as u8 };
    let mut i = 0;
    while i < notes.len() {
        result.notes[i] = notes[i];
        i += 1;
    }
    result
}

const KNOCK: CueNote = CueNote { wave: CueWave::Triangle, hz_end: 147.0, ..tone(0, 60, 196.0, 25, 0.4) };
const RING_LOW: CueNote = CueNote { wave: CueWave::Fm { ratio: 2.0, index: 1.2 }, ..tone(0, 400, 587.0, 180, 0.25) };
const RING_HIGH: CueNote = CueNote { hz: 740.0, hz_end: 740.0, ..RING_LOW };

/// Stable patch names for settings and sound selection.
pub const CUES: &[(&str, CuePatch)] = &[
    ("Drop", patch(&[CueNote { hz_end: 698.0, ..tone(0, 140, 932.0, 60, 0.35) }])),
    ("Pair", patch(&[tone(0, 110, 659.0, 90, 0.4), tone(120, 180, 988.0, 90, 0.4)])),
    ("Bell", patch(&[CueNote { wave: CueWave::Fm { ratio: 3.5, index: 2.0 }, ..tone(0, 600, 1319.0, 180, 0.5) }])),
    ("Knock", patch(&[KNOCK, CueNote { start_ms: 110, ..KNOCK }])),
    ("Rise", patch(&[tone(0, 160, 523.0, 70, 0.25), tone(90, 160, 659.0, 70, 0.25), tone(180, 160, 784.0, 70, 0.25)])),
    ("Soft", patch(&[CueNote { attack_ms: 40, ..tone(0, 380, 392.0, 140, 0.2) }])),
    ("Ring", patch(&[RING_LOW, RING_HIGH, CueNote { start_ms: 500, ..RING_LOW }, CueNote { start_ms: 500, ..RING_HIGH }])),
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CueShot {
    pub patch: CuePatch,
    pub gain: f32,
}

struct CueShared {
    pending: AtomicU32,
}

/// The device callback owns the oscillators and their playback cursors.
pub struct CueSpeaker {
    rx: SpscConsumer<CueShot>,
    voices: [Option<Voice>; CUE_VOICES],
    shared: Arc<CueShared>,
    next: u32,
    rate: f64,
    gain: f64,
    target_gain: f64,
    gain_frames_left: usize,
}

/// The single producer on the UI thread.
pub struct CueTrigger {
    tx: SpscProducer<CueShot>,
    shared: Arc<CueShared>,
}

pub fn cue_speaker() -> (CueSpeaker, CueTrigger) {
    let (tx, rx) = spsc_ring(CUE_QUEUE);
    let shared = Arc::new(CueShared { pending: AtomicU32::new(0) });
    let speaker = CueSpeaker {
        rx, voices: [const { None }; CUE_VOICES], shared: shared.clone(), next: 0, rate: 0.0,
        gain: 1.0, target_gain: 1.0, gain_frames_left: 0,
    };
    (speaker, CueTrigger { tx, shared })
}

impl CueTrigger {
    /// Queues a sound, returning it on backpressure so the caller can retry.
    pub fn play(&mut self, shot: CueShot) -> Result<(), CueShot> {
        // The callback may finish the shot as soon as push publishes the slot.
        self.shared.pending.fetch_add(1, Ordering::AcqRel);
        if let Err(shot) = self.tx.push(shot) {
            self.shared.pending.fetch_sub(1, Ordering::Release);
            return Err(shot);
        }
        Ok(())
    }

    /// Nothing queued and no voice sounding.
    pub fn idle(&self) -> bool { self.shared.pending.load(Ordering::Acquire) == 0 }
}

fn frames_at(ms: u32, rate: f64) -> usize {
    (f64::from(ms) * rate / 1000.0).round() as usize
}

#[derive(Clone, Copy, Default)]
struct Oscillator {
    start: usize,
    end: usize,
    attack: usize,
    release: usize,
    phase: f64,
    step: f64,
    glide: f64,
    envelope: f64,
    decay: f64,
}

impl Oscillator {
    fn set_rate(&mut self, note: &CueNote, rate: f64, old_rate: f64) {
        self.start = frames_at(note.start_ms.into(), rate);
        self.end = frames_at(u32::from(note.start_ms) + u32::from(note.len_ms), rate);
        self.attack = frames_at(note.attack_ms.max(MIN_ATTACK_MS).into(), rate).max(1);
        self.release = frames_at(3, rate).max(1);
        self.step = if old_rate == 0.0 { TAU * f64::from(note.hz) / rate } else { self.step * (old_rate / rate) };
        self.glide = if note.hz == note.hz_end { 1.0 } else {
            (f64::from(note.hz_end) / f64::from(note.hz)).powf(1.0 / (self.end - self.start).max(1) as f64)
        };
        self.decay = (-1000.0 / (f64::from(note.decay_ms) * rate)).exp();
    }

    fn sample(&mut self, frame: usize, note: &CueNote) -> f64 {
        if frame < self.start || frame >= self.end { return 0.0; }
        let age = frame - self.start + 1;
        self.envelope = if age <= self.attack { age as f64 / self.attack as f64 } else { self.envelope * self.decay };
        let remaining = self.end - frame - 1;
        let mut env = self.envelope;
        if remaining < self.release { env *= remaining as f64 / self.release as f64; }
        self.phase += self.step;
        self.step *= self.glide;
        let wave = match note.wave {
            CueWave::Sine => self.phase.sin(),
            CueWave::Triangle => 1.0 - 4.0 * ((self.phase / TAU + 0.25).fract() - 0.5).abs(),
            CueWave::Fm { ratio, index } => {
                let modulation = (self.phase * f64::from(ratio)).sin() * f64::from(index) * env;
                (self.phase + modulation).sin()
            }
        };
        wave * env * f64::from(note.gain)
    }
}

struct Voice {
    shot: CueShot,
    oscillators: [Oscillator; CUE_NOTES],
    frame: usize,
    end: usize,
    order: u32,
    replacement: Option<CueShot>,
    fade_left: usize,
}

impl Voice {
    fn new(shot: CueShot, order: u32, rate: f64) -> Self {
        let mut voice = Self {
            shot, oscillators: [Oscillator::default(); CUE_NOTES], frame: 0, end: 0,
            order, replacement: None, fade_left: 0,
        };
        voice.set_rate(rate, 0.0);
        voice
    }

    fn set_rate(&mut self, rate: f64, old_rate: f64) {
        if old_rate != 0.0 {
            self.frame = (self.frame as f64 * (rate / old_rate)).round() as usize;
            self.fade_left = (self.fade_left as f64 * (rate / old_rate)).ceil() as usize;
        }
        self.end = frames_at(self.shot.patch.len_ms(), rate);
        let count = usize::from(self.shot.patch.count).min(CUE_NOTES);
        for (osc, note) in self.oscillators.iter_mut().zip(&self.shot.patch.notes[..count]) {
            osc.set_rate(note, rate, old_rate);
        }
    }

    fn sample(&mut self, fade_frames: usize) -> f64 {
        let count = usize::from(self.shot.patch.count).min(CUE_NOTES);
        let mut sum = 0.0;
        for (osc, note) in self.oscillators.iter_mut().zip(&self.shot.patch.notes[..count]) {
            sum += osc.sample(self.frame, note);
        }
        self.frame += 1;
        if self.fade_left > 0 {
            self.fade_left -= 1;
            sum *= self.fade_left as f64 / fade_frames as f64;
        }
        sum * f64::from(self.shot.gain)
    }
}

impl CueSpeaker {
    fn retarget_gain(&mut self, sounding: usize, fade_frames: usize) {
        if sounding == 0 {
            self.gain = 1.0;
            self.target_gain = 1.0;
            self.gain_frames_left = 0;
        } else {
            let target = 1.0 / (sounding as f64).sqrt();
            if target != self.target_gain {
                self.target_gain = target;
                // Each voice can contribute 0.5. If the new voices could clip at the
                // current gain, bring it down over the shortest allowed note attack.
                self.gain_frames_left = if 0.5 * sounding as f64 * self.gain > 1.0 {
                    frames_at(MIN_ATTACK_MS.into(), self.rate).max(1)
                } else {
                    fade_frames
                };
            }
        }
    }

    fn assign(&mut self, shot: CueShot, fade_frames: usize) {
        if shot.patch.len_ms() == 0 {
            self.shared.pending.fetch_sub(1, Ordering::Release);
            return;
        }
        let order = self.next;
        self.next = self.next.wrapping_add(1);
        if let Some(slot) = self.voices.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(Voice::new(shot, order, self.rate));
            return;
        }
        let oldest = self.voices.iter_mut().flatten().max_by_key(|v| order.wrapping_sub(v.order)).unwrap();
        oldest.order = order;
        if oldest.replacement.replace(shot).is_some() {
            // Another steal during the fade supersedes the waiting shot. Keep fading the original.
            self.shared.pending.fetch_sub(1, Ordering::Release);
        } else {
            oldest.fade_left = fade_frames;
        }
    }

    /// Adds the sounding cues equally to all device channels.
    pub fn add_planar(&mut self, rate: f64, frames: usize, channels: usize, data: &mut [f32]) {
        if channels == 0 || frames == 0 || frames > data.len() / channels || !rate.is_finite() || rate <= 0.0 { return; }
        if self.rate != rate {
            for voice in self.voices.iter_mut().flatten() { voice.set_rate(rate, self.rate); }
            if self.gain_frames_left > 0 {
                self.gain_frames_left = (self.gain_frames_left as f64 * (rate / self.rate)).ceil() as usize;
            }
            self.rate = rate;
        }
        let fade_frames = frames_at(5, rate).max(1);
        // Even a producer refilling slots as we pop cannot keep the callback draining forever.
        for _ in 0..CUE_QUEUE {
            let Some(shot) = self.rx.pop() else { break };
            self.assign(shot, fade_frames);
        }
        let mut sounding = self.voices.iter().flatten().count();
        if sounding == 0 { return; }
        self.retarget_gain(sounding, fade_frames);
        for i in 0..frames {
            let mut sum = 0.0;
            let mut ended = 0;
            for slot in &mut self.voices {
                let Some(voice) = slot else { continue };
                sum += voice.sample(fade_frames);
                let finished = if voice.replacement.is_some() { voice.fade_left == 0 } else { voice.frame >= voice.end };
                if finished {
                    *slot = voice.replacement.take().map(|shot| Voice::new(shot, voice.order, rate));
                    if slot.is_none() { ended += 1; }
                    self.shared.pending.fetch_sub(1, Ordering::Release);
                }
            }
            if self.gain_frames_left > 0 {
                self.gain += (self.target_gain - self.gain) / self.gain_frames_left as f64;
                self.gain_frames_left -= 1;
            }
            let cue = (sum * self.gain).clamp(-1.0, 1.0) as f32;
            for channel in 0..channels { data[channel * frames + i] += cue; }
            if ended > 0 {
                sounding -= ended;
                self.retarget_gain(sounding, fade_frames);
                if sounding == 0 { break; }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(name: &str) -> CueShot {
        let &(_, patch) = CUES.iter().find(|&&(id, _)| id == name).expect("named cue");
        CueShot { patch, gain: 1.0 }
    }

    #[test]
    fn a_cue_starts_whole_at_the_first_callback_and_ends() {
        let sound = shot("Drop");
        for rate in [48_000, 8_000, 384_000] {
            let (mut speaker, mut trigger) = cue_speaker();
            trigger.play(sound).unwrap();
            assert!(!trigger.idle(), "the shot is pending while the device is closed");
            let end = sound.patch.len_ms() as usize * rate / 1000;
            let first = rate / 100;
            let mut samples = vec![0.0; end + rate / 20];
            speaker.add_planar(rate as f64, first, 1, &mut samples[..first]);
            assert!(samples[0] != 0.0 && samples[0].abs() < 0.01, "quiet attack from frame zero at {rate} Hz");
            assert!(samples[..first].iter().any(|s| s.abs() > 0.1), "attack rises in the first block");
            assert!(!trigger.idle(), "attack is still sounding");
            speaker.add_planar(rate as f64, end - first - 1, 1, &mut samples[first..end - 1]);
            assert!(!trigger.idle(), "one frame remains");
            speaker.add_planar(rate as f64, 1, 1, &mut samples[end - 1..end]);
            assert!(trigger.idle(), "the last frame releases the voice");
            speaker.add_planar(rate as f64, samples.len() - end, 1, &mut samples[end..]);
            assert!(samples[end - 1..].iter().all(|&s| s == 0.0), "release ends in exact silence");
        }
    }

    fn render_rise(rate: usize, block: usize, channels: usize) -> Vec<f32> {
        let sound = shot("Rise");
        let (mut speaker, mut trigger) = cue_speaker();
        trigger.play(sound).unwrap();
        let mut output = vec![0.0; sound.patch.len_ms() as usize * rate / 1000];
        let mut buffer = vec![0.0; block * channels];
        for chunk in output.chunks_mut(block) {
            let frames = chunk.len();
            let data = &mut buffer[..frames * channels];
            data.fill(0.0);
            speaker.add_planar(rate as f64, frames, channels, data);
            chunk.copy_from_slice(&data[..frames]);
            for channel in data.chunks_exact(frames).skip(1) {
                assert_eq!(channel, chunk, "each planar channel gets the same cue");
            }
        }
        output
    }

    fn power(samples: &[f32], hz: f64, rate: f64) -> f64 {
        let coeff = 2.0 * (std::f64::consts::TAU * hz / rate).cos();
        let (mut a, mut b) = (0.0, 0.0);
        for &sample in samples { (a, b) = (f64::from(sample) + coeff * a - b, a); }
        (a * a + b * b - coeff * a * b) / (samples.len() as f64).powi(2)
    }

    #[test]
    fn the_sound_does_not_depend_on_block_size_or_channels() {
        let mono = render_rise(48_000, 480, 1);
        let stereo = render_rise(48_000, 37, 2);
        for (a, b) in mono.iter().zip(stereo) {
            assert!((a - b).abs() < 1e-5, "block boundaries preserve phase and envelope");
        }
        let samples = render_rise(44_100, 37, 1);
        for (note, hz) in [523.0, 659.0, 784.0].into_iter().enumerate() {
            let start = note * 90 * 44_100 / 1000;
            let window = &samples[start..start + 70 * 44_100 / 1000];
            let fundamental = power(window, hz, 44_100.0);
            for probe in [hz - 25.0, hz + 25.0, 523.0, 659.0, 784.0] {
                if probe != hz {
                    assert!(fundamental > power(window, probe, 44_100.0), "note {note} must peak at {hz} Hz over {probe} Hz");
                }
            }
        }
    }

    #[test]
    fn a_new_voice_ramps_the_mix_instead_of_stepping_it() {
        const RATE: f64 = 48_000.0;
        let soft = shot("Soft");
        let drop = CueShot { gain: 0.1, ..shot("Drop") };
        let solo = |shot: CueShot| {
            let (mut speaker, mut trigger) = cue_speaker();
            trigger.play(shot).unwrap();
            let frames = frames_at(shot.patch.len_ms(), RATE);
            let mut samples = vec![0.0; frames];
            speaker.add_planar(RATE, frames, 1, &mut samples);
            samples
        };
        let steepest = |samples: &[f32]| {
            samples.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max)
        };
        let soft_alone = solo(soft);
        let drop_alone = solo(drop);
        let limit = steepest(&soft_alone) + steepest(&drop_alone) + 0.0005;

        // Soft is near a crest at both transitions, where a step in gain is most audible.
        let start = 2000;
        let end = start + drop_alone.len();
        let fade = frames_at(5, RATE);
        let mut mix = vec![0.0; end + fade];
        let (mut speaker, mut trigger) = cue_speaker();
        trigger.play(soft).unwrap();
        speaker.add_planar(RATE, start, 1, &mut mix[..start]);
        trigger.play(drop).unwrap();
        // Drop ends inside a callback. Each gain transition spans several callbacks.
        for block in mix[start..].chunks_mut(37) {
            speaker.add_planar(RATE, block.len(), 1, block);
        }
        let entry = steepest(&mix[start - 1..start + fade]);
        let exit = steepest(&mix[end - 1..end + fade]);
        assert!(entry <= limit, "voice start slope {entry} exceeds {limit} (voice end slope {exit})");
        assert!(exit <= limit, "voice end slope {exit} exceeds {limit}");
        for i in 0..fade {
            let progress = (i + 1) as f32 / fade as f32;
            let reduction = (1.0 - std::f32::consts::FRAC_1_SQRT_2) * progress;
            let entering = (soft_alone[start + i] + drop_alone[i]) * (1.0 - reduction);
            let leaving = soft_alone[end + i] * (std::f32::consts::FRAC_1_SQRT_2 + reduction);
            assert!((mix[start + i] - entering).abs() < 1e-6, "linear voice start ramp at frame {i}");
            assert!((mix[end + i] - leaving).abs() < 1e-6, "linear voice end ramp at frame {i}");
        }
    }

    #[test]
    fn silence_stays_untouched_and_the_mix_is_bounded() {
        let (mut speaker, mut trigger) = cue_speaker();
        let mut idle = [0.25; 64];
        speaker.add_planar(48_000.0, 32, 2, &mut idle);
        assert!(idle.iter().all(|s| s.to_bits() == 0.25f32.to_bits()), "idle leaves existing audio untouched");
        let (mut solo, mut solo_trigger) = cue_speaker();
        let bell = shot("Bell");
        solo_trigger.play(bell).unwrap();
        let mut single = [0.0; 160];
        solo.add_planar(8000.0, 160, 1, &mut single);
        for name in ["Bell", "Ring"] {
            let sound = shot(name);
            for _ in 0..CUE_VOICES + 2 { trigger.play(sound).unwrap(); }
            let mut samples = vec![0.0; (sound.patch.len_ms() as usize + 5) * 8];
            let frames = samples.len();
            speaker.add_planar(8000.0, frames, 1, &mut samples);
            assert!(samples.iter().any(|s| s.abs() > 0.1), "{name} burst is audible");
            assert!(samples.iter().all(|s| s.abs() <= 1.0), "{name} burst stays in range");
            assert!(trigger.idle(), "every stolen and completed shot is accounted for");
        }
        for _ in 0..CUE_VOICES { trigger.play(bell).unwrap(); }
        let mut mix = [0.25; 160];
        speaker.add_planar(8000.0, 160, 1, &mut mix);
        let fade = frames_at(2, 8000.0) as f32;
        for (i, &sample) in single.iter().enumerate() {
            let gain = 1.0 - 0.5 * ((i + 1) as f32 / fade).min(1.0);
            let four_voices = 4.0 * sample * gain;
            assert!(four_voices.abs() <= 1.0, "four Bell attacks would clip at frame {i}: {four_voices}");
            assert!((mix[i] - (0.25 + four_voices)).abs() < 1e-6, "four voices ramp to twice the solo amplitude at frame {i}");
        }

        // Only the oldest of four voices is audible. Compare its stolen tail to the
        // identical oscillator in another speaker that received no replacement.
        let (mut speaker, mut trigger) = cue_speaker();
        let (mut reference, mut reference_trigger) = cue_speaker();
        let silent = CueShot { gain: 0.0, ..bell };
        for tx in [&mut trigger, &mut reference_trigger] {
            tx.play(bell).unwrap();
            for _ in 1..CUE_VOICES { tx.play(silent).unwrap(); }
        }
        for s in [&mut speaker, &mut reference] { s.add_planar(48_000.0, 480, 1, &mut [0.0; 480]); }
        trigger.play(silent).unwrap();
        let mut tail = [0.0; 480];
        let mut original = [0.0; 480];
        speaker.add_planar(48_000.0, 480, 1, &mut tail);
        reference.add_planar(48_000.0, 480, 1, &mut original);
        assert!(original[240..].iter().any(|s| s.abs() > 0.05), "old oscillator still sounding in the reference");
        for i in 0..240 {
            let fade = 1.0 - (i + 1) as f32 / 240.0;
            assert!((tail[i] - original[i] * fade).abs() <= original[i].abs() / 239.0 + 1e-6, "linear steal fade at frame {i}");
        }
        assert!(tail[240..].iter().all(|&s| s == 0.0), "oldest voice is gone after 5 ms");
    }

    #[test]
    fn a_full_queue_gives_the_shot_back() {
        let (mut speaker, mut trigger) = cue_speaker();
        for _ in 0..CUE_QUEUE { trigger.play(shot("Drop")).unwrap(); }
        let retry = shot("Soft");
        assert_eq!(trigger.play(retry), Err(retry));
        speaker.add_planar(48_000.0, 1, 1, &mut [0.0]);
        assert_eq!(trigger.play(retry), Ok(()), "one callback makes queue space");
        let mut rest = vec![0.0; (retry.patch.len_ms() as usize + 5) * 48];
        speaker.add_planar(48_000.0, rest.len(), 1, &mut rest);
        assert!(trigger.idle(), "a failed push leaves no phantom pending shot");
    }

    #[test]
    fn every_patch_is_short_and_in_range() {
        for (i, &(name, patch)) in CUES.iter().enumerate() {
            assert!(!CUES[..i].iter().any(|&(id, _)| name == id), "duplicate id {name}");
            assert!((1..=CUE_NOTES).contains(&(patch.count as usize)), "{name} note count");
            assert!((1..=1200).contains(&patch.len_ms()), "{name} duration");
            let notes = &patch.notes[..patch.count as usize];
            for note in notes {
                assert!(note.len_ms > 0 && note.attack_ms >= 2 && note.decay_ms > 0, "{name} envelope");
                assert!((0.0..=0.5).contains(&note.gain), "{name} note gain");
                for hz in [note.hz, note.hz_end] {
                    assert!(hz > 0.0 && ![440.0, 480.0, 500.0, 700.0, 1100.0].contains(&hz), "{name} frequency {hz}");
                }
                let at = u32::from(note.start_ms);
                let total: f32 = notes.iter().filter(|n| {
                    let start = u32::from(n.start_ms);
                    start <= at && at < start + u32::from(n.len_ms)
                }).map(|n| n.gain).sum();
                assert!(total <= 0.5, "{name} concurrent gains sum to {total} at {at} ms");
            }
        }
    }
}
