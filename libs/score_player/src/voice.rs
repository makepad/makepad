//! One sounding note of a loop: a recipe voice (synth notes, synthesized
//! drums) or a sample voice. Voices live in a fixed pool per loop; starting
//! one copies plain data into a slot and never allocates.

use crate::event::{Env, NoteOpts};
use crate::loop_engine::Sample;
use makepad_audio_dsp::grain::Grains;
use makepad_audio_synth::dsp::{lerp, midi_to_hz};
use makepad_audio_synth::recipe::{Recipe, RecipeVoice};

#[derive(Clone, Copy)]
pub(crate) enum Src {
    Recipe,
    /// A sample voice: its position and step in source frames (the kit
    /// slot it plays is the voice's `slot`, `u8::MAX` for a sampler), the
    /// region it plays and, time-stretched, its two grains.
    Sample { pos: f64, env: f32, attack: f32, release: f32, play: SamplePlay, grains: Grains },
}

/// How a sample voice plays: `step` source frames per output frame (the
/// pitch; negative is backwards) over `from..to`, looping or not. With a
/// finite `time_step` it is time-stretched: the read head moves by
/// `time_step` while grains of `grain` frames play at `step`.
#[derive(Clone, Copy)]
pub(crate) struct SamplePlay {
    pub step: f64,
    pub from: f64,
    pub to: f64,
    pub looped: bool,
    pub time_step: f64,
    pub grain: f64,
    /// The sample's sustain loop (frames `from..to`), wrapped into when
    /// playing forwards past its end.
    pub sustain: Option<(f64, f64)>,
}

pub(crate) struct Voice {
    pub active: bool,
    pub note: f32,
    /// The beat this note is released at; infinite for one-shots.
    pub off_beat: f64,
    pub released: bool,
    pub gain: f32,
    /// The velocity this note started at (a glide's level is relative to it).
    pub vel: f32,
    pub pan_l: f32,
    pub pan_r: f32,
    pub serial: u32,
    /// Kit slot of a hit (for chokes), else `u8::MAX`.
    pub slot: u8,
    pub src: Src,
    pub recipe: RecipeVoice,
    /// Its handle (`play` returns it) and a glide under way.
    pub handle: u32,
    pub pitch: f32,
    pub glide: Option<Glide>,
    /// Custom envelopes on level and cutoff, in beats since note-on.
    pub env: Env,
    pub cutoff_env: Env,
    pub beats_per_frame: f32,
    /// The note's own pitch motion (bend, vibrato, arpeggio), and the
    /// frames it has played.
    pub moves: Option<NoteOpts>,
    pub age_frames: u64,
    /// A keyboard's pitch bend on it, as a ratio (1: none).
    pub bend: f32,
}

/// A voice moving to new values over `frames` frames: pitch as a ratio of
/// its note, level, cutoff (NaN: unchanged).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Glide {
    pub pitch: (f32, f32),
    pub gain: (f32, f32),
    pub cutoff: (f32, f32),
    pub frames: f32,
    pub done: u64,
}

impl Glide {
    fn pitch_at(&self, frame: f32) -> f32 {
        let (from, to) = self.pitch;
        if frame >= self.frames || from == to {
            to
        } else {
            from * (to / from).powf(frame / self.frames)
        }
    }

    fn gain_and_cutoff_at(&self, frame: f32) -> (f32, f32) {
        if frame >= self.frames {
            return (self.gain.1, self.cutoff.1);
        }
        let t = frame / self.frames;
        (lerp(self.gain.0, self.gain.1, t), lerp(self.cutoff.0, self.cutoff.1, t))
    }
}

/// One note-relative control span. The host can split it anywhere.
const CONTROL_FRAMES: usize = 32;

struct Controls<'a> {
    pitch: f32,
    gain: f32,
    gain_step: f32,
    offset: usize,
    cutoff: &'a [f32],
}

impl Controls<'_> {
    fn gain_at(&self, i: usize) -> f32 {
        self.gain + self.gain_step * (self.offset + i) as f32
    }
}

/// Equal-power pan gains for -1..1.
pub fn pan_gains(pan: f32) -> (f32, f32) {
    let p = (pan.clamp(-1.0, 1.0) + 1.0) * std::f32::consts::FRAC_PI_4;
    (p.cos(), p.sin())
}

/// The patch with a note's overrides on every layer.
pub(crate) fn with_opts(recipe: &Recipe, opts: &NoteOpts) -> Recipe {
    let mut recipe = *recipe;
    for layer in recipe.layers.iter_mut().take(recipe.count) {
        for (key, value) in [
            ("cutoff", opts.cutoff), ("q", opts.res), ("a", opts.attack), ("d", opts.decay), ("s", opts.sustain),
            ("r", opts.release), ("drive", opts.drive), ("detune", opts.detune),
        ] {
            if value.is_finite() {
                // A cutoff on an unfiltered layer adds a low-pass: that is
                // what a cutoff on a note means.
                let _ = layer.set_num(key, value);
            }
        }
    }
    recipe
}

impl Voice {
    pub fn idle() -> Voice {
        Voice {
            active: false, note: 0.0, off_beat: f64::INFINITY, released: true, gain: 0.0, vel: 1.0, pan_l: 0.0, pan_r: 0.0, serial: 0,
            slot: u8::MAX, src: Src::Recipe, recipe: RecipeVoice::new(&Recipe::default(), 1.0, None, false, 1),
            handle: 0, pitch: 1.0, glide: None, env: Env::default(), cutoff_env: Env::default(), beats_per_frame: 0.0,
            moves: None, age_frames: 0, bend: 1.0,
        }
    }

    /// A synth note (`note` a MIDI number, fractions allowed).
    pub fn start_note(&mut self, recipe: &Recipe, note: f32, held: bool, seed: u32) {
        self.recipe = RecipeVoice::new(recipe, 1.0, Some(midi_to_hz(note)), held, seed);
        self.src = Src::Recipe;
        self.slot = u8::MAX;
        self.start_common(note);
    }

    /// A synthesized drum voice at `pitch` × as written.
    pub fn start_hit(&mut self, recipe: &Recipe, pitch: f32, slot: u8, seed: u32) {
        self.recipe = RecipeVoice::new(recipe, pitch, None, false, seed);
        self.src = Src::Recipe;
        self.slot = slot;
        self.start_common(60.0);
    }

    pub fn start_sample(&mut self, play: SamplePlay, kit: u8, attack: f32, release: f32, note: f32) {
        let backwards = if play.time_step.is_finite() { play.time_step < 0.0 } else { play.step < 0.0 };
        let pos = if backwards { play.to - 1.0 } else { play.from };
        let grains = Grains::new(play.grain, pos, if play.step < 0.0 { -1.0 } else { 1.0 });
        self.src = Src::Sample { pos, env: if attack > 0.0 { 0.0 } else { 1.0 }, attack, release, play, grains };
        self.slot = kit;
        self.start_common(note);
    }

    fn start_common(&mut self, note: f32) {
        self.pitch = 1.0;
        self.glide = None;
        self.env = Env::default();
        self.cutoff_env = Env::default();
        self.moves = None;
        self.age_frames = 0;
        self.handle = 0;
        self.active = true;
        self.released = false;
        self.note = note;
        self.off_beat = f64::INFINITY;
    }

    pub fn set_velocity(&mut self, velocity: f32, gain: f32) {
        self.vel = velocity;
        self.gain = velocity * gain;
        if let Src::Recipe = self.src {
            self.recipe.set_velocity(velocity);
        }
    }

    pub fn release(&mut self) {
        self.off_beat = f64::INFINITY;
        if self.released {
            return;
        }
        self.released = true;
        if let Src::Recipe = self.src {
            self.recipe.release();
        }
    }

    /// Start gliding to `note` (NaN: stay) or `by` semitones from where it
    /// is, to level `amp` (a velocity; NaN: stay), to `cutoff`, over `frames`.
    pub fn glide_to(&mut self, note: f32, by: f32, amp: f32, cutoff: f32, frames: f32) {
        let cutoff_now = self.recipe.recipe.layers.first().map_or(f32::NAN, |l| l.cutoff);
        let pitch_to = if note.is_finite() {
            2f32.powf((note - self.note) / 12.0)
        } else if by.is_finite() {
            self.pitch * 2f32.powf(by / 12.0)
        } else {
            self.pitch
        };
        let gain_to = if amp.is_finite() && self.vel > 0.0 { self.gain * amp.max(0.0) / self.vel } else { self.gain };
        if amp.is_finite() && self.vel > 0.0 {
            self.vel = amp.max(0.0);
        }
        self.glide = Some(Glide {
            pitch: (self.pitch, pitch_to),
            gain: (self.gain, gain_to),
            cutoff: (cutoff_now, cutoff),
            frames: frames.max(1.0),
            done: 0,
        });
    }

    /// The note's pitch motion, when it has one.
    pub fn set_moves(&mut self, opts: &NoteOpts) {
        self.moves = opts.moves().then_some(*opts);
    }

    /// ADD this voice into `l`/`r`. Sample pitch at the span midpoint
    /// and ramp level and cutoff between the two envelope endpoints.
    pub fn render(&mut self, l: &mut [f32], r: &mut [f32], scratch: &mut [f32], rate: f32, sample: Option<&Sample>) {
        let mut at = 0;
        while at < l.len() {
            if self.glide.is_none() && self.env.n == 0 && self.cutoff_env.n == 0 && self.moves.is_none() {
                let controls = Controls { pitch: self.pitch, gain: self.gain, gain_step: 0.0, offset: 0, cutoff: &[] };
                return self.render_block(&mut l[at..], &mut r[at..], scratch, rate, sample, controls);
            }
            // Anchor to the glide (or note) so an unrelated event that
            // splits the host's buffer cannot move the control points.
            let elapsed = self.glide.map_or(self.age_frames, |g| g.done);
            let offset = elapsed as usize % CONTROL_FRAMES;
            let start = (elapsed - offset as u64) as f32;
            let span = self.glide.map_or(CONTROL_FRAMES, |g| {
                ((g.frames - start).ceil() as usize).clamp(offset + 1, CONTROL_FRAMES)
            });
            let k = (l.len() - at).min(span - offset);
            let age = (self.age_frames - offset as u64) as f32;
            let mid = age + span as f32 * 0.5;
            let mut pitch = self.glide.map_or(self.pitch, |g| g.pitch_at(start + span as f32 * 0.5));
            if let Some(moves) = &self.moves {
                pitch *= 2f32.powf(moves.pitch_offset(mid * self.beats_per_frame, mid / rate.max(1.0)) / 12.0);
            }
            let point = |frame: f32| {
                let beats = (age + frame) * self.beats_per_frame;
                let (mut gain, mut cutoff) = self.glide.map_or((self.gain, f32::NAN), |g| g.gain_and_cutoff_at(start + frame));
                if self.env.n > 0 {
                    gain *= self.env.level(beats).max(0.0);
                }
                if self.cutoff_env.n > 0 {
                    cutoff = self.cutoff_env.level(beats).clamp(20.0, 20_000.0);
                }
                (gain, cutoff)
            };
            let (gain, from) = point(0.0);
            let (end_gain, to) = point(span as f32);
            let gain_step = (end_gain - gain) / span as f32;
            let mut hz = [0.0; CONTROL_FRAMES];
            let cutoff = if to.is_finite() {
                for (i, c) in hz[..k].iter_mut().enumerate() {
                    *c = lerp(from, to, (offset + i) as f32 / span as f32);
                }
                &hz[..k]
            } else {
                &[][..]
            };
            let controls = Controls { pitch, gain, gain_step, offset, cutoff };
            self.render_block(&mut l[at..at + k], &mut r[at..at + k], scratch, rate, sample, controls);
            if let Some(mut g) = self.glide {
                g.done += k as u64;
                let done = g.done as f32;
                self.pitch = g.pitch_at(done);
                let (gain, cutoff) = g.gain_and_cutoff_at(done);
                self.gain = gain;
                if cutoff.is_finite() {
                    let recipe = &mut self.recipe.recipe;
                    for layer in recipe.layers.iter_mut().take(recipe.count) {
                        layer.cutoff = cutoff;
                    }
                }
                self.glide = (done < g.frames).then_some(g);
            }
            self.age_frames += k as u64;
            at += k;
        }
    }

    fn render_block(&mut self, l: &mut [f32], r: &mut [f32], scratch: &mut [f32], rate: f32, sample: Option<&Sample>, controls: Controls<'_>) {
        let n = l.len();
        let scratch = &mut scratch[..n];
        scratch.fill(0.0);
        let pitch = controls.pitch * self.bend;
        // The right side of a stereo source; `scratch` is its left (or mono).
        let mut stereo_r = [0.0f32; crate::CHUNK];
        let stereo = match &mut self.src {
            Src::Recipe => {
                self.recipe.render_stereo(scratch, &mut stereo_r[..n], rate, pitch, controls.cutoff);
                if self.recipe.finished() {
                    self.active = false;
                }
                true
            }
            Src::Sample { pos, env, attack, release, play, grains } => {
                let Some(sample) = sample.filter(|sample| sample.len() > 1) else {
                    self.active = false;
                    return;
                };
                let last = (sample.len() - 1) as f64;
                let up = if *attack > 0.0 { 1.0 / (*attack * rate) } else { 1.0 };
                let down = 1.0 / (release.max(0.002) * rate);
                let right = sample.right.as_deref();
                let read = |ch: &[f32], x: f64| -> f32 {
                    let x = x.clamp(0.0, last);
                    let at = (x as usize).min(ch.len().saturating_sub(2));
                    let frac = (x - at as f64) as f32;
                    ch[at] + (ch[at + 1] - ch[at]) * frac
                };
                let (from, to) = (play.from.max(0.0), play.to.min(last + 1.0));
                let span = (to - from).max(1.0);
                let step = play.step * pitch as f64;
                let stretched = play.time_step.is_finite();
                let sustain = play.sustain.filter(|_| !play.looped && step > 0.0 && !stretched);
                for i in 0..n {
                    if let Some((a, b)) = sustain {
                        if *pos >= b {
                            *pos = a + (*pos - b).rem_euclid((b - a).max(1.0));
                        }
                    }
                    if *pos < from || *pos >= to {
                        if !play.looped {
                            self.active = false;
                            break;
                        }
                        *pos = from + (*pos - from).rem_euclid(span);
                    }
                    if *env <= 0.0 && self.released {
                        self.active = false;
                        break;
                    }
                    *env = if self.released { (*env - down).max(0.0) } else { (*env + up).min(1.0) };
                    let (a, b) = if stretched {
                        let (mut a, mut b) = (0.0, 0.0);
                        for (x, w) in grains.next(*pos, step) {
                            let x = x.clamp(from, to - 1.0);
                            a += read(&sample.left, x) * w;
                            if let Some(right) = right {
                                b += read(right, x) * w;
                            }
                        }
                        *pos += play.time_step;
                        (a, b)
                    } else {
                        let a = read(&sample.left, *pos);
                        let b = right.map_or(0.0, |right| read(right, *pos));
                        *pos += step;
                        (a, b)
                    };
                    scratch[i] = a * *env;
                    stereo_r[i] = b * *env;
                }
                right.is_some()
            }
        };
        let right = if stereo { &stereo_r[..n] } else { &*scratch };
        for i in 0..n {
            let gain = controls.gain_at(i);
            l[i] += scratch[i] * gain * self.pan_l;
            r[i] += right[i] * gain * self.pan_r;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn octave_glide_reaches_six_semitones_halfway_and_ramps_level_every_frame() {
        let sample = Sample::new(vec![1.0; 256].into(), None, 48_000.0);
        let play = SamplePlay { step: 1.0, from: 0.0, to: 256.0, looped: false, time_step: f64::NAN, grain: 0.0, sustain: None };
        let mut v = Voice::idle();
        v.start_sample(play, u8::MAX, 0.0, 0.1, 60.0);
        v.set_velocity(1.0, 1.0);
        v.pan_l = 1.0;
        v.glide_to(72.0, f32::NAN, 0.0, f32::NAN, 96.0);
        let mut l = [0.0; 96];
        v.render(&mut l[..47], &mut [0.0; 47], &mut [0.0; 47], 48_000.0, Some(&sample));
        let Src::Sample { pos: before, .. } = v.src else { unreachable!() };
        v.render(&mut l[47..48], &mut [0.0], &mut [0.0], 48_000.0, Some(&sample));
        let Src::Sample { pos, .. } = v.src else { unreachable!() };
        assert!((pos - before - std::f64::consts::SQRT_2).abs() < 1e-6);
        assert!((v.pitch - std::f32::consts::SQRT_2).abs() < 1e-6);
        v.render(&mut l[48..], &mut [0.0; 48], &mut [0.0; 48], 48_000.0, Some(&sample));
        assert_eq!((v.pitch, v.gain), (2.0, 0.0));
        for (i, &x) in l.iter().enumerate() {
            assert!((x - (1.0 - i as f32 / 96.0)).abs() < 1e-6, "frame {i}: {x}");
        }
    }

    #[test]
    fn callback_splits_do_not_move_a_notes_modulation() {
        let recipe = Recipe::parse("saw lp=200 a=0 s=1").unwrap();
        let render = |chunk| {
            let mut v = Voice::idle();
            v.start_note(&recipe, 60.0, true, 42);
            v.set_velocity(0.7, 1.0);
            v.pan_l = 1.0;
            v.beats_per_frame = 1.0 / 128.0;
            v.env.pts[1] = [1.0, 1.0];
            v.env.n = 2;
            v.glide_to(84.0, f32::NAN, 0.5, 8000.0, 87.0);
            let mut out = [0.0; 128];
            for block in out.chunks_mut(chunk) {
                v.render(block, &mut [0.0; 128], &mut [0.0; 128], 48_000.0, None);
            }
            assert_eq!(v.recipe.recipe.layers[0].cutoff, 8000.0);
            assert!(out.iter().any(|x| x.abs() > 0.01));
            out
        };
        assert_eq!(render(128), render(7));
    }
}
