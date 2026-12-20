//! Renders the standardized stereo WAV audition clips of the physical-modeling
//! instrument family (48 kHz, 16-bit PCM) for listening checks.
//!
//! The family, and the Willow Flute (*Pajupilli*) above all, is inspired by
//! **Jyrki Alakuijala**'s `pajupilli` simulated-instrument work. Every phrase
//! here is an original composition.
//!
//! ```text
//! makepad run makepad-phys-instruments --example render_audition -- [out_dir]
//! ```
//! `out_dir` defaults to `local/audition/phys-instruments` in the checkout.
//!
//! A level survey first plays one mezzo-forte note on every model and prints
//! its level; each part is then balanced to a common loudness (a quieter
//! Volume for a hot model, so its output clipper stays idle, or mix gain for
//! a quiet one). Each clip is peak-normalised to -1.2 dBFS, its own dynamics
//! kept; every part's raw peak and the normalising gain are printed.
//!
//! Every part plays its own individual instrument
//! ([`PhysicalKind::build_with_variation`]), so two violins in the quartet are
//! two instruments. Ensemble parts are played by players who are not
//! quantised: each enters up to 12 ms early or late, and each note starts
//! within 6 ms and ends within 25 ms of the written time. Solo parts play the
//! score exactly.

#![forbid(unsafe_code)]

use makepad_phys_instruments::{midi_to_hz, PhysControl, PhysicalKind};
use std::f64::consts::TAU;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const RATE: u32 = 48_000;
const FS: f64 = RATE as f64;
const BLOCK: usize = 256;
/// What a part may ring on after its last event, in seconds.
const TAIL: f64 = 6.0;
/// The peak each clip is normalised to (-1.2 dBFS).
const PEAK: f32 = 0.871;
/// Where a model's output clipper starts to bend.
const KNEE: f32 = 0.891;
/// The loudness every part is balanced to (RMS of a held mezzo-forte note).
const TARGET_DB: f32 = -24.0;
/// An ensemble player's entry offset, onset spread and release spread (s).
const ENTRY_SPREAD: f64 = 0.012;
const ONSET_SPREAD: f64 = 0.006;
const RELEASE_SPREAD: f64 = 0.025;

/// Each model's (Volume, mix gain) that brings it to [`TARGET_DB`].
static BALANCE: OnceLock<Vec<(PhysicalKind, f32, f32)>> = OnceLock::new();

/// Plays one v80 note two fifths into every model's compass, prints its
/// level and keeps the balance that evens them out.
fn survey_levels() {
    println!("level survey: one v80 note, RMS over 0.2-1.2 s and peak, Volume 1");
    let frames = (1.2 * FS) as usize;
    let skip = (0.2 * FS) as usize;
    let (mut l, mut r) = (vec![0.0f32; frames], vec![0.0f32; frames]);
    let mut balance = Vec::new();
    for &kind in PhysicalKind::ALL {
        let mut inst = kind.build(RATE as f32);
        let (low, high) = kind.compass();
        let note = low + (high - low) * 2 / 5;
        inst.note_on(note, 80);
        for (cl, cr) in l.chunks_mut(BLOCK).zip(r.chunks_mut(BLOCK)) {
            inst.render(cl, cr);
        }
        let held = l[skip..].iter().chain(&r[skip..]);
        let rms = (held.map(|x| f64::from(x * x)).sum::<f64>() / (2 * (frames - skip)) as f64).sqrt() as f32;
        let peak = l.iter().chain(&r).fold(0.0f32, |a, x| a.max(x.abs()));
        let off = TARGET_DB - db(rms);
        let (volume, gain) = if off < 0.0 { (10f32.powf(off / 20.0), 1.0) } else { (1.0, 10f32.powf(off / 20.0)) };
        println!("  {:<15} note {note:3}: rms {:+6.1} dBFS, peak {:+6.1} dBFS -> volume {volume:.3}, gain {:+5.1} dB", kind.canonical_name(), db(rms), db(peak), db(gain));
        balance.push((kind, volume, gain));
    }
    BALANCE.set(balance).expect("one survey");
}

fn balance_of(kind: PhysicalKind) -> (f32, f32) {
    BALANCE.get().and_then(|b| b.iter().find(|(k, _, _)| *k == kind)).map_or((1.0, 1.0), |&(_, volume, gain)| (volume, gain))
}

/// A MIDI note by name: `"C4"` is 60; `"F#3"`, `"Bb1"`.
fn n(name: &str) -> u8 {
    let base: i32 = match name.as_bytes()[0] {
        b'C' => 0,
        b'D' => 2,
        b'E' => 4,
        b'F' => 5,
        b'G' => 7,
        b'A' => 9,
        b'B' => 11,
        _ => panic!("note {name}"),
    };
    let (accidental, octave) = match name.as_bytes().get(1) {
        Some(b'#') => (1, &name[2..]),
        Some(b'b') => (-1, &name[2..]),
        _ => (0, &name[1..]),
    };
    let octave: i32 = octave.parse().unwrap_or_else(|_| panic!("note {name}"));
    (12 * (octave + 1) + base + accidental) as u8
}

fn db(x: f32) -> f32 {
    20.0 * x.max(1e-9).log10()
}

/// A well-mixed 64-bit hash (splitmix64 finaliser).
fn mix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// A uniform value in `[-1, 1)` from `seed`.
fn unit(seed: u64) -> f64 {
    (mix64(seed) >> 11) as f64 / (1u64 << 52) as f64 - 1.0
}

#[derive(Clone, Copy)]
enum Ev {
    On(u8, u8),
    Off(u8),
    Ctl(PhysControl, f32),
}

/// One instrument's performance: events in seconds from its own start.
#[derive(Clone)]
struct Part {
    kind: PhysicalKind,
    events: Vec<(f64, Ev)>,
    gain: f32,
    pan: f32,
    /// Its Volume against the survey's balance: below 1 for a part played
    /// hotter than one mezzo-forte note (chords, full breath).
    trim: f32,
}

impl Part {
    fn new(kind: PhysicalKind) -> Self {
        Part { kind, events: Vec::new(), gain: 1.0, pan: 0.0, trim: 1.0 }
    }

    fn trim(mut self, trim: f32) -> Self {
        self.trim = trim;
        self
    }

    fn mix(mut self, gain: f32, pan: f32) -> Self {
        self.gain = gain;
        self.pan = pan;
        self
    }

    fn note(&mut self, at: f64, dur: f64, note: u8, vel: u8) {
        self.events.push((at, Ev::On(note, vel)));
        self.events.push((at + dur, Ev::Off(note)));
    }

    fn chord(&mut self, at: f64, dur: f64, notes: &[&str], vel: u8) {
        for name in notes {
            self.note(at, dur, n(name), vel);
        }
    }

    fn ctl(&mut self, at: f64, control: PhysControl, value: f32) {
        self.events.push((at, Ev::Ctl(control, value)));
    }

    /// `control` moved from `from` to `to` over `[t0, t1]`, 100 steps a second.
    fn ramp(&mut self, t0: f64, t1: f64, control: PhysControl, from: f32, to: f32) {
        let steps = ((t1 - t0) * 100.0).ceil().max(1.0) as usize;
        for i in 0..=steps {
            let x = i as f64 / steps as f64;
            self.ctl(t0 + x * (t1 - t0), control, from + (to - from) * x as f32);
        }
    }

    /// The sustain pedal re-taken: up at `at`, down to `depth` just after.
    fn pedal(&mut self, at: f64, depth: f32) {
        self.ctl(at, PhysControl::Sustain, 0.0);
        self.ctl(at + 0.07, PhysControl::Sustain, depth);
    }

    /// A melodic line from `at` at `bpm`: each (note or `"-"` for a rest,
    /// beats), held for `legato` of its length. Returns where it ends.
    fn line(&mut self, at: f64, bpm: f64, legato: f64, vel: u8, notes: &[(&str, f64)]) -> f64 {
        let beat = 60.0 / bpm;
        let mut t = at;
        for &(name, beats) in notes {
            if name != "-" {
                self.note(t, beats * beat * legato, n(name), vel);
            }
            t += beats * beat;
        }
        t
    }

    /// This part as one ensemble player plays it: the whole entry a little
    /// early or late, each note start and end a little off the written time.
    fn as_played_by(&self, player: u64) -> Part {
        let mut part = self.clone();
        let entry = ENTRY_SPREAD * unit(player);
        for (i, (t, ev)) in part.events.iter_mut().enumerate() {
            let seed = player.rotate_left(29) ^ i as u64;
            *t += entry + match ev {
                Ev::On(..) => ONSET_SPREAD * unit(seed),
                Ev::Off(..) => RELEASE_SPREAD * unit(seed),
                Ev::Ctl(..) => 0.0,
            };
        }
        part
    }
}

/// A clip being mixed.
struct Clip {
    name: &'static str,
    l: Vec<f32>,
    r: Vec<f32>,
    /// Parts mixed so far: each gets its own instrument and player.
    parts: u64,
}

impl Clip {
    fn new(name: &'static str) -> Self {
        println!("{name}");
        Clip { name, l: Vec::new(), r: Vec::new(), parts: 0 }
    }

    /// A non-zero seed for the clip's next part.
    fn next_player(&mut self) -> u64 {
        self.parts += 1;
        let name = self.name.bytes().fold(0u64, |h, b| mix64(h ^ u64::from(b)));
        mix64(name ^ self.parts).max(1)
    }

    /// Plays `part` on a fresh individual instrument, mixed in from `at`
    /// seconds: every event lands on its own frame, then the instrument rings out.
    fn add(&mut self, at: f64, part: &Part) {
        let variation = self.next_player();
        self.play(at, part, variation);
    }

    fn play(&mut self, at: f64, part: &Part, variation: u64) {
        let mut inst = part.kind.build_with_variation(RATE as f32, variation);
        let (volume, balance_gain) = balance_of(part.kind);
        inst.control(PhysControl::Volume, volume * part.trim);
        let mut events: Vec<(usize, Ev)> = part.events.iter().map(|&(t, ev)| ((t.max(0.0) * FS).round() as usize, ev)).collect();
        events.sort_by_key(|(frame, _)| *frame);
        let limit = events.last().map_or(0, |(frame, _)| *frame) + (TAIL * FS) as usize;
        let start = (at * FS).round() as usize;
        let gain_l = balance_gain / part.trim * part.gain * (1.0 - part.pan).min(1.0);
        let gain_r = balance_gain / part.trim * part.gain * (1.0 + part.pan).min(1.0);
        let (mut bl, mut br) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
        let (mut frame, mut next, mut peak) = (0usize, 0usize, 0.0f32);
        while frame < limit {
            while next < events.len() && events[next].0 <= frame {
                match events[next].1 {
                    Ev::On(note, vel) => inst.note_on(note, vel),
                    Ev::Off(note) => inst.note_off(note),
                    Ev::Ctl(control, value) => inst.control(control, value),
                }
                next += 1;
            }
            if next == events.len() && !inst.is_active() {
                break;
            }
            let until = events.get(next).map_or(BLOCK, |(f, _)| f - frame);
            let len = until.clamp(1, BLOCK).min(limit - frame);
            inst.render(&mut bl[..len], &mut br[..len]);
            let end = start + frame + len;
            if self.l.len() < end {
                self.l.resize(end, 0.0);
                self.r.resize(end, 0.0);
            }
            for i in 0..len {
                self.l[start + frame + i] += gain_l * bl[i];
                self.r[start + frame + i] += gain_r * br[i];
                peak = peak.max(bl[i].abs()).max(br[i].abs());
            }
            frame += len;
        }
        let clipping = if peak > KNEE { " (into its output clipper)" } else { "" };
        println!("  {:<15} at {at:5.1} s for {:5.1} s, peak {:+6.1} dBFS{clipping}", part.kind.canonical_name(), frame as f64 / FS, db(peak));
    }

    /// Several parts at once (an ensemble), each played by its own player.
    fn add_all(&mut self, at: f64, parts: &[Part]) {
        for part in parts {
            let player = self.next_player();
            self.play(at, &part.as_played_by(player), player);
        }
    }

    fn end(&self) -> f64 {
        self.l.len() as f64 / FS
    }

    fn write(&self, dir: &Path) -> std::io::Result<()> {
        assert!(self.l.iter().chain(&self.r).all(|x| x.is_finite()), "{}: non-finite samples", self.name);
        let peak = self.l.iter().chain(&self.r).fold(0.0f32, |a, x| a.max(x.abs()));
        assert!(peak > 1e-4, "{}: silent", self.name);
        let scale = PEAK / peak;
        let path = dir.join(self.name);
        write_wav(&path, &self.l, &self.r, scale)?;
        println!("  -> {} ({:.1} s, mix peak {:+.1} dBFS, normalised by {:+.1} dB)", path.display(), self.end(), db(peak), db(scale));
        Ok(())
    }
}

/// A 44-byte-header RIFF PCM16 stereo WAV, TPDF-dithered.
fn write_wav(path: &Path, l: &[f32], r: &[f32], scale: f32) -> std::io::Result<()> {
    let frames = l.len().min(r.len());
    let data_len = (frames * 4) as u32;
    let mut bytes = Vec::with_capacity(44 + frames * 4);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&RATE.to_le_bytes());
    bytes.extend_from_slice(&(RATE * 4).to_le_bytes());
    bytes.extend_from_slice(&4u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut uniform = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 40) as f32 / (1u64 << 24) as f32
    };
    for i in 0..frames {
        for x in [l[i], r[i]] {
            let dither = uniform() - uniform();
            let v = (x * scale * 32767.0 + dither).round().clamp(-32768.0, 32767.0) as i16;
            bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    std::fs::write(path, bytes)
}

// ───────────────────────────── 01, 02: piano ─────────────────────────────

fn piano_compass_and_velocity() -> Clip {
    let mut clip = Clip::new("01_piano_compass_and_velocity.wav");
    let mut p = Part::new(PhysicalKind::GrandPiano);
    let mut t = 0.3;
    for name in ["A0", "C2", "C3", "C4", "A4", "C6", "C7", "C8"] {
        p.note(t, 1.1, n(name), 80);
        t += 1.5;
    }
    t += 0.8;
    for name in ["C2", "C4", "C6"] {
        for vel in [20, 45, 70, 95, 120] {
            p.note(t, 0.9, n(name), vel);
            t += 1.15;
        }
        t += 0.6;
    }
    clip.add(0.0, &p);
    clip
}

/// A nocturne in A minor: broken-chord left hand, a singing right hand over
/// half pedal and una corda, a fortissimo climax, and a pedalled coda.
fn piano_piece() -> Clip {
    let mut clip = Clip::new("02_piano_musical_piece.wav");
    // Its pedalled fortissimo climax runs far above one mezzo-forte note.
    let mut p = Part::new(PhysicalKind::GrandPiano).trim(0.5);
    let beat = 60.0 / 72.0;
    let t0 = 0.4;
    let at = |beats: f64| t0 + beats * beat;
    let broken = |p: &mut Part, from: f64, tones: [&str; 5], vel: u8| {
        for (i, k) in [0, 1, 2, 3, 4, 3, 2, 1].into_iter().enumerate() {
            p.note(at(from + 0.5 * i as f64), 0.9 * beat, n(tones[k]), vel);
        }
    };

    // A: una corda, half pedal, piano.
    p.ctl(0.0, PhysControl::Soft, 1.0);
    let chords_a = [["A2", "E3", "A3", "C4", "E4"], ["F2", "C3", "F3", "A3", "C4"], ["C3", "G3", "C4", "E4", "G4"], ["E2", "B2", "D3", "G#3", "B3"]];
    for (bar, tones) in chords_a.into_iter().enumerate() {
        p.pedal(at(4.0 * bar as f64) - 0.02, 0.5);
        broken(&mut p, 4.0 * bar as f64, tones, 38);
    }
    let melody_a = [
        (0.0, 1.5, "E5"), (1.5, 0.5, "D5"), (2.0, 1.0, "C5"), (3.0, 1.0, "B4"),
        (4.0, 1.5, "A4"), (5.5, 0.5, "C5"), (6.0, 2.0, "F5"),
        (8.0, 1.0, "E5"), (9.0, 1.0, "G5"), (10.0, 1.0, "E5"), (11.0, 1.0, "C5"),
        (12.0, 2.0, "B4"), (14.0, 1.0, "G#4"), (15.0, 1.0, "B4"),
    ];
    for (b, len, name) in melody_a {
        p.note(at(b), 0.95 * len * beat, n(name), 62);
    }

    // B: three corde, full pedal, growing to the climax.
    p.ctl(at(16.0) - 0.05, PhysControl::Soft, 0.0);
    let chords_b = [(["A1", "E2", "A2", "C3", "E3"], 55), (["D2", "A2", "D3", "F3", "A3"], 62), (["E2", "B2", "E3", "G#3", "D4"], 72)];
    for (i, (tones, vel)) in chords_b.into_iter().enumerate() {
        let bar = 16.0 + 4.0 * i as f64;
        p.pedal(at(bar) - 0.02, 1.0);
        broken(&mut p, bar, tones, vel);
    }
    let melody_b = [
        (16.0, 1.5, "A5", 80), (17.5, 0.5, "G5", 78), (18.0, 1.0, "F5", 80), (19.0, 1.0, "E5", 82),
        (20.0, 1.0, "D5", 86), (21.0, 1.0, "F5", 88), (22.0, 1.5, "A5", 92), (23.5, 0.5, "G5", 88),
        (24.0, 1.0, "G#5", 96), (25.0, 1.0, "B5", 100), (26.0, 2.0, "E6", 106),
    ];
    for (b, len, name, vel) in melody_b {
        p.note(at(b), 0.95 * len * beat, n(name), vel);
    }
    let climax: [(f64, [&str; 4], [&str; 2], u8); 6] = [
        (28.0, ["A5", "C6", "E6", "A6"], ["A1", "A2"], 120),
        (30.0, ["F5", "A5", "C6", "F6"], ["F1", "F2"], 112),
        (32.0, ["G5", "B5", "D6", "G6"], ["G1", "G2"], 106),
        (34.0, ["E5", "G5", "C6", "E6"], ["C2", "C3"], 98),
        (36.0, ["B4", "D5", "E5", "G#5"], ["E2", "B2"], 76),
        (38.0, ["A4", "C5", "E5", "A5"], ["A1", "A2"], 60),
    ];
    for (b, right, left, vel) in climax {
        p.pedal(at(b) - 0.02, 1.0);
        p.chord(at(b), 1.9 * beat, &right, vel);
        p.chord(at(b), 1.9 * beat, &left, vel.saturating_sub(4));
    }

    // Coda: una corda, the pedal held through a rising arpeggio.
    p.ctl(at(40.0) - 0.05, PhysControl::Soft, 1.0);
    p.pedal(at(40.0) - 0.02, 1.0);
    let rising = ["A3", "C4", "E4", "A4", "C5", "E5", "A5", "C6", "E6", "A6"];
    for (i, name) in rising.into_iter().enumerate() {
        p.note(at(40.0 + 0.5 * i as f64), 0.45 * beat, n(name), 48 - i as u8);
    }
    p.chord(at(46.0), 3.0 * beat, &["A2", "E3", "A3", "C4", "E4"], 40);
    p.ctl(at(52.0), PhysControl::Sustain, 0.0);
    clip.add(0.0, &p);
    clip
}

// ───────────────────────────── 03: willow flute ─────────────────────────────

/// Power of `hz` in `x` (Hann-windowed Goertzel).
fn tone_power(x: &[f32], hz: f64) -> f64 {
    let c = 2.0 * (TAU * hz / FS).cos();
    let len = x.len() as f64;
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for (i, &v) in x.iter().enumerate() {
        let w = 0.5 - 0.5 * (TAU * i as f64 / len).cos();
        let s0 = w * f64::from(v) + c * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - c * s1 * s2) / (len * len)
}

/// The strongest multiple `h` (1..=`max`) of `base` Hz in `x`, if any sounds.
fn dominant_partial(x: &[f32], base: f64, max: u32) -> Option<u32> {
    let (h, power) = (1..=max).map(|h| (h, tone_power(x, base * f64::from(h)))).fold((0, 0.0), |a, b| if b.1 > a.1 { b } else { a });
    (power.sqrt() > 1e-4).then_some(h)
}

/// The breath that makes the willow flute's `tube` speak each partial from
/// rest, open or `stopped`, as (partial in halves of the open pitch, breath):
/// a fresh tongued note at each breath of a sweep, the centre of each
/// partial's range kept.
fn willow_breaths(tube: u8, stopped: bool) -> Vec<(u32, f32)> {
    let half = 0.5 * midi_to_hz(tube);
    let frames = (0.34 * FS) as usize;
    let skip = (0.16 * FS) as usize;
    let (mut l, mut r) = (vec![0.0f32; frames], vec![0.0f32; frames]);
    let mut hits: Vec<(u32, f32)> = Vec::new();
    for step in 0..=48 {
        let breath = 0.04 + 0.02 * step as f32;
        let mut flute = PhysicalKind::WillowFlute.build(RATE as f32);
        flute.control(PhysControl::Stopped, if stopped { 1.0 } else { 0.0 });
        flute.control(PhysControl::Breath, breath);
        flute.note_on(tube, 96);
        for (cl, cr) in l.chunks_mut(BLOCK).zip(r.chunks_mut(BLOCK)) {
            flute.render(cl, cr);
        }
        let mono: Vec<f32> = l[skip..].iter().zip(&r[skip..]).map(|(a, b)| 0.5 * (a + b)).collect();
        if let Some(h) = dominant_partial(&mono, half, 14) {
            hits.push((h, breath));
        }
    }
    let mut map = Vec::new();
    for h in 1..=14 {
        let breaths: Vec<f32> = hits.iter().filter(|(p, _)| *p == h).map(|(_, b)| *b).collect();
        if breaths.len() >= 2 {
            map.push((h, breaths[breaths.len() / 2]));
        }
    }
    let mode = if stopped { "stopped" } else { "open" };
    let listed: Vec<String> = map.iter().map(|(h, b)| format!("{h}/2 at {b:.2}")).collect();
    println!("  willow flute {mode}: partials (x {half:.1} Hz) by breath: {}", listed.join(", "));
    map
}

/// The breath for partial `h` in `map`, or the nearest partial it has.
fn breath_for(map: &[(u32, f32)], h: u32) -> (u32, f32) {
    let &(got, breath) = map.iter().min_by_key(|(p, _)| p.abs_diff(h)).expect("the willow flute speaks no partial");
    if got != h {
        println!("  willow flute: partial {h}/2 does not speak; playing {got}/2");
    }
    (got, breath)
}

/// An overtone tune on one willow-flute tube (D4): even partials open, odd
/// ones stopped, each note tongued with its breath; breath sweeps across the
/// harmonics; and finger stopping on a held note.
fn willow_flute() -> Clip {
    let mut clip = Clip::new("03_willow_flute_pajupilli.wav");
    let tube = n("D4");
    let open = willow_breaths(tube, false);
    let stopped = willow_breaths(tube, true);

    // An opening breath sweep up the open tube's harmonics.
    let mut sweep = Part::new(PhysicalKind::WillowFlute).trim(0.45);
    sweep.ctl(0.0, PhysControl::Breath, 0.06);
    sweep.note(0.0, 4.2, tube, 90);
    sweep.ramp(0.3, 4.0, PhysControl::Breath, 0.06, 0.9);
    clip.add(0.3, &sweep);

    // The tune: (partial in halves of D4, beats): A4 D5 F#5 A5 C6 D6 F#6 A6.
    let tune: [(u32, f64); 30] = [
        (6, 1.0), (8, 1.0), (10, 1.0), (8, 0.5), (7, 0.5),
        (6, 1.0), (5, 1.0), (4, 2.0),
        (5, 0.5), (6, 0.5), (8, 1.0), (10, 1.0), (12, 1.0),
        (10, 1.5), (8, 0.5), (7, 1.0), (6, 1.0),
        (8, 1.0), (6, 1.0), (5, 1.0), (4, 1.0),
        (3, 1.0), (4, 1.0), (6, 2.0),
        (7, 0.5), (8, 0.5), (10, 1.0), (8, 1.0), (6, 1.0),
        (8, 3.0),
    ];
    let mut melody = Part::new(PhysicalKind::WillowFlute).trim(0.45);
    let beat = 60.0 / 104.0;
    let mut t = 0.0;
    for (h, beats) in tune {
        let is_stopped = h % 2 == 1;
        let (_, breath) = breath_for(if is_stopped { &stopped } else { &open }, h);
        melody.ctl(t, PhysControl::Stopped, if is_stopped { 1.0 } else { 0.0 });
        melody.ctl(t, PhysControl::Breath, breath);
        melody.note(t, (beats * beat - 0.035).max(0.05), tube, 96);
        t += beats * beat;
    }
    let at = clip.end() + 0.4;
    clip.add(at, &melody);

    // Finger stopping on a held, slurred note, then a slow sweep up and down.
    let (_, breath) = breath_for(&open, 4);
    let mut fingers = Part::new(PhysicalKind::WillowFlute).trim(0.45);
    fingers.ctl(0.0, PhysControl::Breath, breath);
    fingers.note(0.0, 4.9, tube, 90);
    for i in 0..8 {
        fingers.ctl(0.4 + 0.55 * i as f64, PhysControl::Stopped, if i % 2 == 0 { 1.0 } else { 0.0 });
    }
    fingers.ctl(5.0, PhysControl::Stopped, 0.0);
    let at = clip.end() + 0.6;
    clip.add(at, &fingers);

    let mut long = Part::new(PhysicalKind::WillowFlute).trim(0.45);
    long.ctl(0.0, PhysControl::Breath, 0.06);
    long.note(0.0, 9.6, tube, 90);
    long.ramp(0.3, 5.3, PhysControl::Breath, 0.06, 1.0);
    long.ramp(5.3, 9.3, PhysControl::Breath, 1.0, 0.06);
    let at = clip.end() + 0.6;
    clip.add(at, &long);

    let mut stopped_sweep = Part::new(PhysicalKind::WillowFlute).trim(0.45);
    stopped_sweep.ctl(0.0, PhysControl::Stopped, 1.0);
    stopped_sweep.ctl(0.0, PhysControl::Breath, 0.06);
    stopped_sweep.note(0.0, 5.4, tube, 90);
    stopped_sweep.ramp(0.3, 5.1, PhysControl::Breath, 0.06, 1.0);
    let at = clip.end() + 0.5;
    clip.add(at, &stopped_sweep);
    clip
}

// ───────────────────────────── 04: woodwinds ─────────────────────────────

fn woodwinds() -> Clip {
    let mut clip = Clip::new("04_woodwinds_ensemble.wav");

    let mut flute = Part::new(PhysicalKind::ConcertFlute);
    flute.ctl(0.0, PhysControl::Modulation, 0.35);
    flute.line(0.1, 96.0, 0.92, 85, &[
        ("G5", 1.0), ("A5", 0.5), ("B5", 0.5), ("D6", 1.5), ("C6", 0.5),
        ("B5", 1.0), ("G5", 1.0), ("E6", 2.0),
        ("D6", 0.5), ("C6", 0.5), ("B5", 0.5), ("A5", 0.5), ("G5", 2.0),
    ]);

    // Chalumeau up across the break into the clarion, and back.
    let mut clarinet = Part::new(PhysicalKind::Clarinet);
    clarinet.line(0.1, 84.0, 0.94, 82, &[
        ("E3", 1.0), ("G3", 0.5), ("B3", 0.5), ("E4", 1.0), ("F#4", 0.5), ("G4", 0.5),
        ("A4", 1.0), ("B4", 1.0), ("D5", 1.0), ("E5", 1.0),
        ("G5", 2.0), ("E5", 1.0), ("B4", 1.0), ("E4", 3.0),
    ]);

    let mut sax = Part::new(PhysicalKind::Saxophone);
    let bpm = 92.0;
    sax.ctl(0.0, PhysControl::Modulation, 0.3);
    sax.line(0.1, bpm, 0.93, 90, &[
        ("D4", 0.5), ("F4", 0.5), ("G4", 0.5), ("Ab4", 0.5), ("A4", 1.0), ("C5", 1.5),
        ("A4", 0.5), ("G4", 0.5), ("F4", 0.5), ("D4", 2.0),
    ]);
    let scoop = 0.1 + 3.0 * 60.0 / bpm;
    sax.ctl(scoop - 0.005, PhysControl::PitchBend, -1.0);
    sax.ramp(scoop, scoop + 0.15, PhysControl::PitchBend, -1.0, 0.0);

    let mut oboe = Part::new(PhysicalKind::Oboe);
    oboe.ctl(0.0, PhysControl::Modulation, 0.3);
    oboe.line(0.1, 80.0, 0.93, 84, &[
        ("A4", 1.0), ("C#5", 0.5), ("E5", 0.5), ("F#5", 1.0), ("E5", 1.0),
        ("D5", 0.5), ("C#5", 0.5), ("B4", 1.0), ("A4", 2.0),
    ]);

    let mut bassoon = Part::new(PhysicalKind::Bassoon);
    let end = bassoon.line(0.1, 120.0, 0.45, 92, &[
        ("G2", 0.5), ("D3", 0.5), ("B2", 0.5), ("G2", 0.5), ("C3", 0.5), ("E3", 0.5), ("G3", 1.0),
        ("F#3", 0.5), ("A3", 0.5), ("D3", 1.0),
    ]);
    bassoon.line(end, 120.0, 0.95, 88, &[("G2", 3.0)]);

    let mut at = 0.3;
    for solo in [flute, clarinet, sax, oboe, bassoon] {
        clip.add(at, &solo);
        at = clip.end() + 0.3;
    }

    // The quintet: a chorale in G.
    let voices: [(PhysicalKind, [&str; 5], f32); 5] = [
        (PhysicalKind::ConcertFlute, ["D6", "E6", "E6", "F#6", "G6"], -0.35),
        (PhysicalKind::Oboe, ["B5", "B5", "C6", "C6", "B5"], -0.15),
        (PhysicalKind::Clarinet, ["G5", "G5", "G5", "A5", "G5"], 0.1),
        (PhysicalKind::Saxophone, ["D5", "E5", "E5", "D5", "D5"], 0.3),
        (PhysicalKind::Bassoon, ["G2", "E2", "C3", "D3", "G2"], 0.0),
    ];
    let parts: Vec<Part> = voices
        .iter()
        .map(|(kind, notes, pan)| {
            let mut part = Part::new(*kind).mix(1.0, *pan);
            part.ctl(0.0, PhysControl::Modulation, 0.2);
            let line: Vec<(&str, f64)> = notes.iter().enumerate().map(|(i, name)| (*name, if i == 4 { 4.0 } else { 2.0 })).collect();
            part.line(0.1, 66.0, 0.95, 78, &line);
            part
        })
        .collect();
    let at = clip.end() + 0.4;
    clip.add_all(at, &parts);
    clip
}

// ───────────────────────────── 05: brass ─────────────────────────────

fn brass() -> Clip {
    let mut clip = Clip::new("05_brass_fanfare.wav");

    // Trumpet: a warm pianissimo G4 swelling to a brassy fortissimo, then a fanfare.
    // Its full-breath crescendo steepens into a far peakier wave than one mezzo-forte note.
    let mut trumpet = Part::new(PhysicalKind::Trumpet).trim(0.7);
    trumpet.ctl(0.0, PhysControl::Breath, 0.22);
    trumpet.ctl(0.0, PhysControl::Brightness, 0.25);
    trumpet.note(0.1, 4.6, n("G4"), 40);
    trumpet.ramp(0.4, 4.5, PhysControl::Breath, 0.22, 1.0);
    trumpet.ramp(0.4, 4.5, PhysControl::Brightness, 0.25, 1.0);
    trumpet.ctl(5.1, PhysControl::Breath, 0.8);
    trumpet.ctl(5.1, PhysControl::Brightness, 0.7);
    trumpet.line(5.3, 112.0, 0.85, 110, &[
        ("C5", 0.5), ("C5", 0.25), ("C5", 0.25), ("G5", 1.5), ("E5", 0.5), ("C5", 1.0), ("G4", 1.0), ("C5", 2.0),
    ]);
    clip.add(0.3, &trumpet);

    let mut horn = Part::new(PhysicalKind::FrenchHorn);
    horn.ctl(0.0, PhysControl::Modulation, 0.1);
    horn.line(0.1, 84.0, 0.9, 95, &[
        ("C4", 0.5), ("F4", 0.5), ("A4", 0.5), ("C5", 1.5), ("A4", 0.5), ("F4", 0.5), ("G4", 1.0), ("C4", 1.0), ("F4", 2.0),
    ]);
    let at = clip.end() + 0.3;
    clip.add(at, &horn);

    // Trombone: slide glissandi up a fifth and back, then down a fourth.
    let mut trombone = Part::new(PhysicalKind::Trombone);
    trombone.note(0.1, 4.2, n("Bb2"), 92);
    trombone.ramp(0.9, 2.0, PhysControl::PitchBend, 0.0, 7.0);
    trombone.ramp(2.8, 3.8, PhysControl::PitchBend, 7.0, 0.0);
    trombone.note(4.7, 3.0, n("F3"), 96);
    trombone.ramp(5.4, 6.6, PhysControl::PitchBend, 0.0, -5.0);
    trombone.ctl(7.9, PhysControl::PitchBend, 0.0);
    let at = clip.end() + 0.3;
    clip.add(at, &trombone);

    let mut tuba = Part::new(PhysicalKind::Tuba);
    tuba.line(0.1, 60.0, 0.95, 96, &[("Bb1", 2.0), ("F1", 2.0), ("Eb2", 1.0), ("D2", 1.0), ("C2", 1.0), ("F1", 1.0), ("Bb1", 3.0)]);
    let at = clip.end() + 0.3;
    clip.add(at, &tuba);

    // The 4-part chorale in Bb.
    let voices: [(PhysicalKind, [&str; 7], f32); 4] = [
        (PhysicalKind::Trumpet, ["D5", "Eb5", "C5", "D5", "Eb5", "C5", "D5"], -0.45),
        (PhysicalKind::FrenchHorn, ["F4", "G4", "A4", "Bb4", "G4", "A4", "F4"], -0.15),
        (PhysicalKind::Trombone, ["Bb3", "Bb3", "Eb4", "G3", "Bb3", "F3", "Bb3"], 0.2),
        (PhysicalKind::Tuba, ["Bb1", "Eb2", "F2", "G1", "Eb2", "F1", "Bb1"], 0.45),
    ];
    let parts: Vec<Part> = voices
        .iter()
        .map(|(kind, notes, pan)| {
            let mut part = Part::new(*kind).mix(1.0, *pan);
            let line: Vec<(&str, f64)> = notes.iter().enumerate().map(|(i, name)| (*name, if i == 6 { 4.0 } else { 2.0 })).collect();
            part.line(0.1, 63.0, 0.95, 88, &line);
            part
        })
        .collect();
    let at = clip.end() + 0.4;
    clip.add_all(at, &parts);
    clip
}

// ───────────────────────────── 06: plucked ─────────────────────────────

fn plucked() -> Clip {
    let mut clip = Clip::new("06_plucked_strings.wav");

    // Nylon guitar: a p-i-m-a arpeggio in triplets, then a rolled chord.
    let mut nylon = Part::new(PhysicalKind::NylonGuitar);
    let triplet = 60.0 / 66.0 / 3.0;
    let bars = [["A2", "A3", "C4", "E4"], ["D3", "A3", "D4", "F4"], ["E2", "B3", "D4", "G#4"], ["A2", "A3", "C4", "E4"]];
    let mut t = 0.1;
    for tones in bars {
        nylon.note(t, 12.0 * triplet, n(tones[0]), 78);
        for k in [1, 2, 3, 2, 1, 2, 3, 2, 1, 2, 3] {
            t += triplet;
            nylon.note(t, 3.0 * triplet, n(tones[k]), 62);
        }
        t += triplet;
    }
    for (i, name) in ["A2", "E3", "A3", "C4", "E4"].into_iter().enumerate() {
        nylon.note(t + 0.035 * i as f64, 3.0, n(name), 72);
    }
    clip.add(0.3, &nylon);

    // Steel guitar: strummed down, down, up, up, down, up (six-string forte strums).
    let mut steel = Part::new(PhysicalKind::SteelGuitar).trim(0.7);
    let beat = 60.0 / 100.0;
    let shapes: [&[&str]; 4] = [
        &["G2", "B2", "D3", "G3", "B3", "G4"],
        &["C3", "E3", "G3", "C4", "E4"],
        &["D3", "A3", "D4", "F#4"],
        &["G2", "B2", "D3", "G3", "B3", "G4"],
    ];
    let mut bar_at = 0.1;
    for (bar, shape) in shapes.into_iter().enumerate() {
        let last = bar == 3;
        let strums: &[(f64, bool)] = if last { &[(0.0, true)] } else { &[(0.0, true), (1.0, true), (1.5, false), (2.5, false), (3.0, true), (3.5, false)] };
        let ring = if last { 3.5 } else { 4.0 * beat - 0.03 };
        for &(b, down) in strums {
            let at = bar_at + b * beat;
            let hold = (bar_at + ring - at).max(0.05);
            if down {
                for (i, name) in shape.iter().enumerate() {
                    steel.note(at + 0.012 * i as f64, hold - 0.012 * i as f64, n(name), 100);
                }
            } else {
                for (i, name) in shape.iter().rev().take(4).enumerate() {
                    steel.note(at + 0.009 * i as f64, hold - 0.009 * i as f64, n(name), 78);
                }
            }
        }
        bar_at += 4.0 * beat;
    }
    let at = clip.end() + 0.2;
    clip.add(at, &steel);

    // Concert harp: rolled arpeggios under the pedal, then a pedalled glissando.
    let mut harp = Part::new(PhysicalKind::ConcertHarp).trim(0.7);
    harp.ctl(0.0, PhysControl::Sustain, 1.0);
    let mut t = 0.1;
    let up = ["Eb2", "Bb2", "Eb3", "G3", "Bb3", "Eb4", "G4", "Bb4", "Eb5", "G5", "Bb5", "Eb6"];
    for name in up.iter().chain(up.iter().rev().skip(1).take(8)) {
        harp.note(t, 0.3, n(name), 80);
        t += 0.11;
    }
    t += 0.4;
    harp.pedal(t - 0.02, 1.0);
    for name in ["Ab2", "Eb3", "Ab3", "C4", "Eb4", "Ab4", "C5", "Eb5", "Ab5"] {
        harp.note(t, 0.3, n(name), 78);
        t += 0.12;
    }
    t += 0.6;
    harp.pedal(t - 0.02, 1.0);
    for name in ["Eb4", "F4", "G4", "Ab4", "Bb4", "C5", "D5", "Eb5", "F5", "G5", "Ab5", "Bb5", "C6", "D6", "Eb6"] {
        harp.note(t, 0.3, n(name), 72);
        t += 0.04;
    }
    harp.chord(t + 0.3, 0.3, &["Eb3", "Bb3", "G4"], 70);
    harp.ctl(t + 4.0, PhysControl::Sustain, 0.0);
    let at = clip.end() + 0.2;
    clip.add(at, &harp);

    // Kantele: a five-beat motif over open D and A drones, strings left ringing.
    let mut kantele = Part::new(PhysicalKind::Kantele);
    kantele.ctl(0.0, PhysControl::Sustain, 1.0);
    let beat = 60.0 / 132.0;
    let motif = [
        ["D4", "F4", "A4", "G4", "F4"],
        ["E4", "G4", "F4", "E4", "D4"],
        ["A4", "A4", "G4", "F4", "G4"],
        ["A4", "-", "G4", "E4", "D4"],
    ];
    let mut t = 0.1;
    for octave_up in [false, true] {
        for bar in motif {
            kantele.chord(t, 0.3, &["D3", "A3"], 58);
            for name in bar {
                if name != "-" {
                    let note = n(name) + if octave_up { 12 } else { 0 };
                    kantele.note(t, 0.3, note, 84);
                }
                t += beat;
            }
        }
    }
    kantele.chord(t, 0.3, &["D3", "A3", "D4"], 70);
    kantele.ctl(t + 3.5, PhysControl::Sustain, 0.0);
    let at = clip.end() + 0.2;
    clip.add(at, &kantele);
    clip
}

// ───────────────────────────── 07: bowed ─────────────────────────────

fn bowed() -> Clip {
    let mut clip = Clip::new("07_bowed_strings.wav");

    let mut violin = Part::new(PhysicalKind::Violin);
    violin.ctl(0.0, PhysControl::Modulation, 0.5);
    violin.line(0.1, 60.0, 0.98, 82, &[
        ("G4", 1.0), ("D5", 1.0), ("B5", 1.5), ("A5", 0.5),
        ("G5", 1.0), ("F#5", 0.5), ("E5", 0.5), ("D5", 2.0),
        ("E5", 0.5), ("F#5", 0.5), ("G5", 1.0), ("B5", 1.0), ("D6", 1.0),
        ("C6", 1.0), ("B5", 0.5), ("A5", 0.5), ("G5", 3.0),
    ]);
    clip.add(0.3, &violin);

    let mut cello = Part::new(PhysicalKind::Cello);
    cello.ctl(0.0, PhysControl::Modulation, 0.45);
    cello.line(0.1, 66.0, 0.97, 84, &[
        ("C2", 1.0), ("G2", 1.0), ("C3", 1.0), ("E3", 1.0),
        ("G3", 1.0), ("C4", 1.5), ("B3", 0.5),
        ("A3", 1.0), ("D4", 1.0), ("G4", 2.0),
        ("F4", 0.5), ("E4", 0.5), ("D4", 1.0), ("C4", 3.0),
    ]);
    let at = clip.end() + 0.3;
    clip.add(at, &cello);

    // Viola: a dark C-string phrase climbing to the A string and back.
    let mut viola = Part::new(PhysicalKind::Viola);
    viola.ctl(0.0, PhysControl::Modulation, 0.45);
    viola.line(0.1, 63.0, 0.97, 80, &[
        ("C3", 1.0), ("G3", 1.0), ("Eb4", 1.5), ("D4", 0.5),
        ("C4", 1.0), ("Bb3", 0.5), ("Ab3", 0.5), ("G3", 2.0),
        ("Ab3", 0.5), ("Bb3", 0.5), ("C4", 1.0), ("F4", 1.0), ("Ab4", 1.0),
        ("G4", 1.0), ("F4", 0.5), ("Eb4", 0.5), ("C4", 3.0),
    ]);
    let at = clip.end() + 0.3;
    clip.add(at, &viola);

    // Contrabass: a slow walk down to the low E string, then up to a held D3.
    let mut bass = Part::new(PhysicalKind::Contrabass);
    bass.ctl(0.0, PhysControl::Modulation, 0.4);
    bass.line(0.1, 58.0, 0.96, 86, &[
        ("D2", 1.0), ("A1", 1.0), ("F#1", 1.0), ("E1", 2.0),
        ("G1", 1.0), ("B1", 1.0), ("D2", 1.0), ("E2", 1.0),
        ("F#2", 1.0), ("A2", 1.0), ("D3", 3.0),
    ]);
    let at = clip.end() + 0.3;
    clip.add(at, &bass);

    // The quartet: a chorale in D.
    let voices: [(PhysicalKind, [&str; 7], f32); 4] = [
        (PhysicalKind::Violin, ["F#5", "G5", "E5", "D5", "D5", "C#5", "D5"], -0.5),
        (PhysicalKind::Violin, ["A4", "B4", "C#5", "B4", "B4", "A4", "A4"], -0.2),
        (PhysicalKind::Viola, ["D4", "D4", "G4", "F#4", "G4", "E4", "F#4"], 0.2),
        (PhysicalKind::Cello, ["D3", "G2", "A2", "B2", "G2", "A2", "D2"], 0.5),
    ];
    let parts: Vec<Part> = voices
        .iter()
        .map(|(kind, notes, pan)| {
            let mut part = Part::new(*kind).mix(1.0, *pan);
            part.ctl(0.0, PhysControl::Modulation, 0.35);
            let line: Vec<(&str, f64)> = notes.iter().enumerate().map(|(i, name)| (*name, if i == 6 { 4.0 } else { 2.0 })).collect();
            part.line(0.1, 56.0, 0.97, 76, &line);
            part
        })
        .collect();
    let at = clip.end() + 0.4;
    clip.add_all(at, &parts);
    clip
}

// ───────────────────────────── 08: mallets ─────────────────────────────

fn mallets() -> Clip {
    let mut clip = Clip::new("08_mallets_percussion.wav");

    // Marimba: an arpeggio up and down, then a crescendo roll.
    let mut marimba = Part::new(PhysicalKind::Marimba).trim(0.6);
    let sixteenth = 60.0 / 110.0 / 4.0;
    let mut t = 0.1;
    for name in ["C3", "E3", "G3", "C4", "E4", "G4", "C5", "E5", "G5", "C6", "A5", "F5", "C5", "A4", "F4", "C4", "A3", "F3"] {
        marimba.note(t, 0.5, n(name), 90);
        t += sixteenth;
    }
    t += 0.3;
    let strokes = 34;
    for i in 0..strokes {
        let pair: [&str; 2] = if i % 2 == 0 { ["C4", "G4"] } else { ["E4", "C5"] };
        let vel = 55 + (40 * i / strokes) as u8;
        marimba.chord(t, 0.12, &pair, vel);
        t += 1.0 / 14.0;
    }
    marimba.chord(t, 1.0, &["C3", "C4", "E4", "G4", "C5"], 100);
    clip.add(0.3, &marimba);

    // Vibraphone: pedalled chords with the fan's tremolo, then a dry line.
    let mut vibe = Part::new(PhysicalKind::Vibraphone).trim(0.4);
    vibe.ctl(0.0, PhysControl::Modulation, 0.55);
    let changes: [&[&str]; 5] = [
        &["F3", "A3", "C4", "E4"],
        &["G3", "B3", "D4", "E4"],
        &["F3", "A3", "C4", "D4"],
        &["F3", "B3", "D4", "G4"],
        &["G3", "B3", "C4", "E4"],
    ];
    let mut t = 0.1;
    for chord in changes {
        vibe.pedal(t - 0.03, 1.0);
        vibe.chord(t, 0.3, chord, 82);
        t += 2.2;
    }
    t += 1.6;
    vibe.ctl(t - 0.05, PhysControl::Sustain, 0.0);
    vibe.ctl(t - 0.05, PhysControl::Modulation, 0.0);
    vibe.line(t, 90.0, 0.9, 80, &[("E5", 1.0), ("D5", 0.5), ("C5", 0.5), ("B4", 1.0), ("A4", 0.5), ("G4", 1.5)]);
    let at = clip.end() + 0.2;
    clip.add(at, &vibe);

    // Celesta: a music-box melody over broken chords.
    let mut celesta = Part::new(PhysicalKind::Celesta);
    let eighth = 60.0 / 96.0 / 2.0;
    celesta.line(0.1, 192.0, 0.9, 84, &[
        ("E6", 1.0), ("G6", 1.0), ("C7", 1.0), ("B6", 1.0), ("A6", 1.0), ("G6", 1.0), ("E6", 1.0), ("G6", 1.0),
        ("F6", 1.0), ("D6", 1.0), ("B5", 1.0), ("D6", 1.0), ("C6", 4.0),
    ]);
    let mut t = 0.1;
    for group in [["C5", "G5", "E5", "G5"], ["C5", "A5", "F5", "A5"], ["B4", "G5", "D5", "G5"], ["C5", "G5", "E5", "G5"]] {
        for name in group {
            celesta.note(t, eighth, n(name), 58);
            t += eighth;
        }
    }
    let at = clip.end() + 0.2;
    clip.add(at, &celesta);

    let mut glock = Part::new(PhysicalKind::Glockenspiel);
    glock.line(0.1, 240.0, 0.9, 100, &[("G6", 1.0), ("C7", 1.0), ("E7", 1.0), ("G7", 1.0), ("E7", 1.0), ("C7", 1.0), ("D7", 1.0), ("B6", 1.0), ("C7", 4.0)]);
    let at = clip.end() + 0.2;
    clip.add(at, &glock);

    // Tubular chimes: a peal left ringing under the damper pedal.
    let mut chimes = Part::new(PhysicalKind::TubularChimes);
    chimes.ctl(0.0, PhysControl::Sustain, 1.0);
    let mut t = 0.1;
    for name in ["F5", "D5", "C5", "A4", "C5", "D5", "F5", "G4"] {
        chimes.note(t, 0.5, n(name), 100);
        t += 1.3;
    }
    chimes.ctl(t + 3.0, PhysControl::Sustain, 0.0);
    let at = clip.end() + 0.2;
    clip.add(at, &chimes);
    clip
}

// ───────────────────────────── 09: chamber mix ─────────────────────────────

/// Piano, flute, violin, cello, harp and marimba together in D.
fn chamber_mix() -> Clip {
    let mut clip = Clip::new("09_full_chamber_mix.wav");
    let bpm = 84.0;
    let beat = 60.0 / bpm;
    let arpeggios = [
        ["D3", "A3", "D4", "F#4", "A4", "D5", "A4", "F#4"],
        ["B2", "F#3", "B3", "D4", "F#4", "B4", "F#4", "D4"],
        ["G2", "D3", "G3", "B3", "D4", "G4", "D4", "B3"],
        ["A2", "E3", "A3", "C#4", "E4", "A4", "E4", "C#4"],
    ];

    let mut piano = Part::new(PhysicalKind::GrandPiano).mix(0.8, 0.0);
    let piano_chords: [(&[&str], &[&str]); 5] = [
        (&["D2", "D3"], &["F#4", "A4", "D5"]),
        (&["B1", "B2"], &["F#4", "B4", "D5"]),
        (&["G1", "G2"], &["G4", "B4", "D5"]),
        (&["A1", "A2"], &["E4", "A4", "C#5"]),
        (&["D2", "D3"], &["F#4", "A4", "D5"]),
    ];
    for (bar, (left, right)) in piano_chords.into_iter().enumerate() {
        let at = 0.1 + 4.0 * bar as f64 * beat;
        piano.pedal(at - 0.02, 0.8);
        piano.chord(at, 3.6 * beat, left, 52);
        piano.chord(at + beat, 1.8 * beat, right, 44);
        piano.chord(at + 3.0 * beat, 0.9 * beat, right, 40);
    }
    piano.ctl(0.1 + 22.0 * beat, PhysControl::Sustain, 0.0);

    let mut flute = Part::new(PhysicalKind::ConcertFlute).mix(1.0, -0.35);
    flute.ctl(0.0, PhysControl::Modulation, 0.35);
    flute.line(0.1, bpm, 0.95, 82, &[
        ("A5", 1.0), ("F#5", 0.5), ("G5", 0.5), ("A5", 1.0), ("D6", 1.0),
        ("B5", 1.5), ("A5", 0.5), ("F#5", 2.0),
        ("G5", 1.0), ("B5", 1.0), ("D6", 1.0), ("E6", 1.0),
        ("C#6", 1.0), ("A5", 1.0), ("E6", 2.0),
        ("D6", 4.0),
    ]);

    let mut violin = Part::new(PhysicalKind::Violin).mix(0.8, -0.55);
    violin.ctl(0.0, PhysControl::Modulation, 0.4);
    violin.line(0.1, bpm, 0.97, 70, &[
        ("D5", 2.0), ("F#5", 2.0), ("D5", 2.0), ("B4", 2.0), ("B4", 2.0), ("D5", 2.0), ("E5", 2.0), ("C#5", 2.0), ("F#5", 4.0),
    ]);

    let mut cello = Part::new(PhysicalKind::Cello).mix(0.9, 0.5);
    cello.ctl(0.0, PhysControl::Modulation, 0.35);
    cello.line(0.1, bpm, 0.97, 76, &[
        ("D3", 2.0), ("A2", 2.0), ("B2", 2.0), ("F#2", 2.0), ("G2", 2.0), ("D3", 2.0), ("A2", 2.0), ("E2", 2.0), ("D2", 4.0),
    ]);

    let mut harp = Part::new(PhysicalKind::ConcertHarp).mix(0.7, 0.3);
    let mut marimba = Part::new(PhysicalKind::Marimba).mix(0.5, 0.6);
    let marimba_tones = [["D4", "A4", "D5", "A4"], ["B3", "F#4", "B4", "F#4"], ["G3", "D4", "G4", "D4"], ["A3", "E4", "A4", "E4"]];
    for (bar, (arpeggio, tones)) in arpeggios.iter().zip(marimba_tones).enumerate() {
        let at = 0.1 + 4.0 * bar as f64 * beat;
        harp.pedal(at - 0.02, 1.0);
        for (i, name) in arpeggio.iter().enumerate() {
            harp.note(at + 0.5 * i as f64 * beat, 0.3, n(name), 64);
            marimba.note(at + 0.5 * i as f64 * beat, 0.2, n(tones[i % 4]), 50);
        }
    }
    let last = 0.1 + 16.0 * beat;
    harp.pedal(last - 0.02, 1.0);
    for (i, name) in ["D3", "A3", "D4", "F#4", "A4", "D5"].into_iter().enumerate() {
        harp.note(last + 0.06 * i as f64, 0.3, n(name), 66);
    }
    harp.ctl(last + 6.0 * beat, PhysControl::Sustain, 0.0);
    marimba.chord(last, 0.4, &["D4", "A4", "D5"], 54);

    clip.add_all(0.3, &[piano, flute, violin, cello, harp, marimba]);
    clip
}

fn main() -> std::io::Result<()> {
    let dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../local/audition/phys-instruments"));
    std::fs::create_dir_all(&dir)?;
    survey_levels();
    let clips: [fn() -> Clip; 9] = [
        piano_compass_and_velocity,
        piano_piece,
        willow_flute,
        woodwinds,
        brass,
        plucked,
        bowed,
        mallets,
        chamber_mix,
    ];
    for make in clips {
        make().write(&dir)?;
    }
    Ok(())
}
