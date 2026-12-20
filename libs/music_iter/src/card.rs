//! The scorecard: a repeatable, objective reading of a rendered song, each
//! line a measurement, a 0-100 score against the targets of
//! MUSIC-AGENTS.md (mixing targets, amateur mistakes) and what to fix. The
//! same song always reads the same.
//!
//! Lines: loudness, peaks (clipping), dynamics, spectral balance, masking,
//! low-end mono, width, groove, harmony, melody, energy curve,
//! transitions, evolution (stagnation), buried parts (only when there are
//! some), and the sung lead's pitch when the song sings.
//!
//! What counts as right depends on the genre ([`GenreProfile`]). A part the
//! genre expects and the song lacks scores [`MISSING`]; it never drops out of
//! the total.

use makepad_audio_dsp::loudness;
use crate::render::{Role, Song};
use makepad_score_live::compose::Played;
use makepad_score_live::listen::{self, Clash, DARK_GRACE_DB, TILT};
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq)]
pub struct Metric {
    pub key: String,
    /// 0..100.
    pub score: f32,
    /// The measurement, in words a mixer uses.
    pub value: String,
    /// What would raise it (empty when it is fine).
    pub fix: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Card {
    pub metrics: Vec<Metric>,
}

/// Each line's weight in the total.
const WEIGHTS: [(&str, f32); 15] = [
    ("loudness", 1.0),
    ("peaks", 1.0),
    ("dynamics", 0.7),
    ("balance", 1.0),
    ("masking", 1.0),
    ("low_mono", 0.7),
    ("width", 0.5),
    ("groove", 0.8),
    ("harmony", 1.0),
    ("melody", 1.0),
    ("energy", 1.2),
    ("transitions", 0.8),
    ("vocal_pitch", 0.8),
    ("evolution", 0.8),
    ("parts", 1.0),
];

/// The score of a line whose part the genre expects and the song lacks.
pub const MISSING: f32 = 25.0;

impl Card {
    pub fn total(&self) -> f32 {
        let (mut sum, mut weight) = (0.0, 0.0);
        for m in &self.metrics {
            let w = WEIGHTS.iter().find(|(k, _)| *k == m.key).map_or(1.0, |(_, w)| *w);
            sum += m.score * w;
            weight += w;
        }
        if weight > 0.0 { sum / weight } else { 0.0 }
    }

    pub fn get(&self, key: &str) -> Option<&Metric> {
        self.metrics.iter().find(|m| m.key == key)
    }

    /// One line: the total and every score.
    pub fn compact(&self) -> String {
        let mut out = format!("{:.0}", self.total());
        for m in &self.metrics {
            out.push_str(&format!(" · {} {:.0}", m.key, m.score));
        }
        out
    }

    /// The weakest lines with their fixes, for the model and the person.
    pub fn weakest(&self, n: usize) -> Vec<&Metric> {
        let mut v: Vec<&Metric> = self.metrics.iter().filter(|m| m.score < 85.0).collect();
        v.sort_by(|a, b| a.score.total_cmp(&b.score));
        v.truncate(n);
        v
    }

    /// Tab-separated lines: key, score, value, fix.
    pub fn to_tsv(&self) -> String {
        let mut out = format!("total\t{:.1}\t\t\n", self.total());
        for m in &self.metrics {
            out.push_str(&format!("{}\t{:.1}\t{}\t{}\n", m.key, m.score, m.value.replace('\t', " "), m.fix.replace('\t', " ")));
        }
        out
    }

    pub fn from_tsv(text: &str) -> Card {
        let metrics = text
            .lines()
            .filter_map(|line| {
                let mut f = line.split('\t');
                let key = f.next()?.to_string();
                let score = f.next()?.parse().ok()?;
                (key != "total").then(|| Metric { key, score, value: f.next().unwrap_or("").into(), fix: f.next().unwrap_or("").into() })
            })
            .collect();
        Card { metrics }
    }

    /// The text the model reads.
    pub fn report(&self) -> String {
        let mut out = format!("scorecard total {:.0}/100\n", self.total());
        for m in &self.metrics {
            out.push_str(&format!("- {} {:.0}: {}{}\n", m.key, m.score, m.value, if m.fix.is_empty() { String::new() } else { format!(" -> {}", m.fix) }));
        }
        out
    }
}

/// Keep `next` over `prev`: the total rises and no line falls by more
/// than `REGRESSION` points.
pub const REGRESSION: f32 = 8.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub delta: f32,
    pub regressions: Vec<(String, f32, f32)>,
    pub keep: bool,
}

pub fn compare(prev: &Card, next: &Card) -> Verdict {
    let delta = next.total() - prev.total();
    let regressions: Vec<(String, f32, f32)> = prev
        .metrics
        .iter()
        .filter_map(|a| next.get(&a.key).filter(|b| a.score - b.score > REGRESSION).map(|b| (a.key.clone(), a.score, b.score)))
        .collect();
    Verdict { delta, keep: delta > 0.25 && regressions.is_empty(), regressions }
}

fn clamp(v: f32) -> f32 {
    v.clamp(0.0, 100.0)
}

/// A score of 100 inside `lo..hi`, falling by `slope` per unit outside.
fn band(v: f32, lo: f32, hi: f32, slope: f32) -> f32 {
    clamp(100.0 - slope * if v < lo { lo - v } else if v > hi { v - hi } else { 0.0 })
}

fn db(x: f64) -> f32 {
    (10.0 * x.max(1e-20).log10()) as f32
}

// ------------------------------------------------------------- filters

#[derive(Clone, Copy)]
struct Biquad {
    b: [f32; 3],
    a: [f32; 2],
    z: [f32; 2],
}

impl Biquad {
    fn new(kind: u8, hz: f32, q: f32, rate: f32) -> Biquad {
        let w = std::f32::consts::TAU * hz / rate;
        let (s, c) = w.sin_cos();
        let alpha = s / (2.0 * q);
        let a0 = 1.0 + alpha;
        let b = match kind {
            0 => [(1.0 - c) / 2.0, 1.0 - c, (1.0 - c) / 2.0],   // low-pass
            1 => [(1.0 + c) / 2.0, -(1.0 + c), (1.0 + c) / 2.0], // high-pass
            _ => [alpha, 0.0, -alpha],                          // band-pass
        };
        Biquad { b: [b[0] / a0, b[1] / a0, b[2] / a0], a: [-2.0 * c / a0, (1.0 - alpha) / a0], z: [0.0; 2] }
    }

    fn run(&mut self, x: f32) -> f32 {
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

/// `x` through a chain, as energy per frame of `hop` samples.
fn frames(x: &[f32], chain: &[Biquad], hop: usize) -> Vec<f64> {
    let mut chain = chain.to_vec();
    let mut out = Vec::with_capacity(x.len() / hop + 1);
    let mut acc = 0.0f64;
    for (i, v) in x.iter().enumerate() {
        let mut y = *v;
        for f in chain.iter_mut() {
            y = f.run(y);
        }
        acc += (y * y) as f64;
        if (i + 1) % hop == 0 {
            out.push(acc / hop as f64);
            acc = 0.0;
        }
    }
    out
}

fn energy(x: &[f32], chain: &[Biquad]) -> f64 {
    let f = frames(x, chain, 4800);
    f.iter().sum::<f64>() / f.len().max(1) as f64
}

// ------------------------------------------------------------- the card

/// The kind of music a song is judged as.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GenreProfile {
    #[default]
    ClubEdm,
    Ambient,
    AcousticBand,
    HipHopLofi,
    Chiptune,
    ClassicalPiano,
}

/// A genre's targets.
#[derive(Clone, Copy, Debug)]
pub struct GenreSpec {
    /// Integrated loudness (LUFS) and how far off still counts as on it.
    pub target_lufs: f32,
    pub lufs_tolerance: f32,
    /// Loudness range (LU) and peak-to-loudness (dB).
    pub lra_range: (f32, f32),
    pub plr_range: (f32, f32),
    /// Octave bands, 31 Hz to 16 kHz, dB under the loudest.
    pub spectral_tilt: [f32; 10],
    /// Side against mid above 150 Hz (dB).
    pub width_range: (f32, f32),
    pub expects_drums: bool,
    pub expects_bass: bool,
    pub expects_melody: bool,
    pub expects_low_mono: bool,
    /// Bars one chord, or one unchanged phrase, may hold before it is told.
    pub static_bars: usize,
}

impl GenreProfile {
    pub fn spec(self) -> GenreSpec {
        let club = GenreSpec {
            target_lufs: -10.0, lufs_tolerance: 1.0, lra_range: (3.0, 9.0), plr_range: (8.0, 12.0), spectral_tilt: TILT, width_range: (-14.0, -5.0),
            expects_drums: true, expects_bass: true, expects_melody: true, expects_low_mono: true, static_bars: 16,
        };
        match self {
            Self::ClubEdm => club,
            Self::Ambient => GenreSpec {
                target_lufs: -17.0, lufs_tolerance: 3.0, lra_range: (2.0, 12.0), plr_range: (8.0, 20.0), width_range: (-14.0, -2.0),
                spectral_tilt: [-9.0, -3.0, 0.0, -2.0, -5.0, -9.0, -13.0, -17.0, -22.0, -30.0],
                expects_drums: false, expects_bass: false, expects_melody: false, expects_low_mono: false, static_bars: 64,
            },
            Self::AcousticBand => GenreSpec {
                target_lufs: -14.0, lufs_tolerance: 2.0, lra_range: (4.0, 12.0), plr_range: (9.0, 16.0), width_range: (-16.0, -4.0),
                spectral_tilt: [-12.0, -4.0, 0.0, -1.0, -3.0, -6.0, -9.0, -13.0, -17.0, -25.0],
                ..club
            },
            Self::HipHopLofi => GenreSpec {
                target_lufs: -13.0, lufs_tolerance: 2.0, lra_range: (2.0, 9.0), plr_range: (7.0, 13.0), width_range: (-18.0, -5.0),
                spectral_tilt: [-4.0, 0.0, -2.0, -5.0, -8.0, -11.0, -14.0, -18.0, -23.0, -32.0],
                expects_melody: false, static_bars: 32, ..club
            },
            Self::Chiptune => GenreSpec {
                // Chip sound is often plain mono.
                target_lufs: -12.0, lufs_tolerance: 2.0, lra_range: (2.0, 10.0), plr_range: (6.0, 14.0), width_range: (-200.0, -5.0),
                spectral_tilt: [-9.0, -2.0, 0.0, -2.0, -3.0, -6.0, -8.0, -10.0, -13.0, -20.0],
                expects_low_mono: false, ..club
            },
            Self::ClassicalPiano => GenreSpec {
                target_lufs: -20.0, lufs_tolerance: 4.0, lra_range: (5.0, 18.0), plr_range: (10.0, 24.0), width_range: (-20.0, -3.0),
                spectral_tilt: [-24.0, -12.0, -5.0, 0.0, -2.0, -6.0, -12.0, -19.0, -27.0, -38.0],
                expects_drums: false, expects_bass: false, expects_melody: true, expects_low_mono: false, static_bars: 16,
            },
        }
    }

    /// The profile a style text asks for; club when it names none.
    pub fn infer(style_text: &str) -> GenreProfile {
        let text = format!(" {} ", words(style_text).join(" "));
        let has = |list: &[&str]| list.iter().any(|w| text.contains(&format!(" {w} ")));
        if has(&["chiptune", "chip tune", "8 bit", "8bit", "chip music"]) {
            Self::Chiptune
        } else if has(&["lofi", "lo fi", "hip hop", "hiphop", "boom bap", "trap"]) {
            Self::HipHopLofi
        } else if has(&["house", "techno", "trance", "edm", "dubstep", "drum and bass", "dnb", "synthwave", "club", "electro"]) {
            Self::ClubEdm
        } else if has(&["ambient", "drone", "meditation", "soundscape"]) {
            Self::Ambient
        } else if has(&["classical", "solo piano", "piano solo", "nocturne", "sonata", "baroque", "romantic era", "etude"]) {
            Self::ClassicalPiano
        } else if has(&["acoustic", "band", "folk", "jazz", "rock", "country", "blues"]) {
            Self::AcousticBand
        } else {
            Self::ClubEdm
        }
    }
}

fn words(text: &str) -> Vec<String> {
    text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
}

pub struct Opts {
    /// Integrated loudness to aim at (LUFS).
    pub target_lufs: f32,
    pub genre: GenreProfile,
    /// The style lives on repetition (techno, drone, minimal): one chord
    /// held for bars is no fault, and no hook is asked for.
    pub hypnotic: bool,
}

impl Opts {
    pub fn for_genre(genre: GenreProfile) -> Self {
        Opts { target_lufs: genre.spec().target_lufs, genre, hypnotic: genre == GenreProfile::Ambient }
    }

    /// From a style text: its genre, and whether it is a hypnotic one.
    pub fn for_style(style_text: &str) -> Self {
        let mut opts = Self::for_genre(GenreProfile::infer(style_text));
        opts.hypnotic |= words(style_text).iter().any(|w| matches!(w.as_str(), "techno" | "drone" | "minimal"));
        opts
    }
}

impl Default for Opts {
    fn default() -> Self {
        Opts::for_genre(GenreProfile::ClubEdm)
    }
}

pub fn score(song: &Song, opts: &Opts) -> Card {
    let mix = &song.mix;
    let rate = mix.rate;
    let (l, r) = (&mix.left[..], &mix.right[..]);
    let mid: Vec<f32> = l.iter().zip(r).map(|(a, b)| 0.5 * (a + b)).collect();
    let side: Vec<f32> = l.iter().zip(r).map(|(a, b)| 0.5 * (a - b)).collect();
    let mut metrics = Vec::new();
    let mut push = |key: &str, score: f32, value: String, fix: &str| metrics.push(Metric { key: key.into(), score: clamp(score), value, fix: if score < 85.0 { fix.to_string() } else { String::new() } });
    let mut spec = opts.genre.spec();
    spec.expects_melody &= !opts.hypnotic;
    let bar = mix.beats_per_bar.max(1.0);
    let bar_of = |beat: f64| (beat / bar).floor().max(0.0) as usize;
    // Bars the song lasts, by its last note.
    let bars = mix.played.iter().map(|p| bar_of(p.beat) + 1).max().unwrap_or(0);
    let role = |p: &Played| song.roles.iter().find(|(n, _)| *n == p.loop_name).map_or(Role::Other, |(_, r)| *r);
    let is_bass = |name: &str| song.roles.iter().any(|(n, r)| n == name && *r == Role::Bass);
    let has_drums = mix.played.iter().any(|p| role(p) == Role::Drums);
    let has_bass = mix.played.iter().any(|p| !p.hit && role(p) == Role::Bass);

    // Loudness, peaks, dynamics.
    let loud = loudness::measure(l, r, rate as f64);
    let lufs = loud.lufs as f32;
    push("loudness", band(lufs, opts.target_lufs - spec.lufs_tolerance, opts.target_lufs + spec.lufs_tolerance, 15.0), format!("{lufs:.1} LUFS integrated (aim {:.0})", opts.target_lufs), if lufs < opts.target_lufs { "raise the master limiter's gain, or add the master chain" } else { "lower the limiter's gain" });
    let overs = l.iter().chain(r).filter(|v| v.abs() >= 0.999).count();
    let tp = loud.true_peak as f32;
    push("peaks", 100.0 - 40.0 * (tp + 1.0).max(0.0) - (overs as f32).min(50.0), format!("true peak {tp:.1} dBTP, {overs} samples at full scale"), "keep the true peak under -1 dBTP: lower the limiter's gain or ceiling");
    let plr = tp - lufs;
    let lra = loud.lra as f32;
    let ((plr_lo, plr_hi), (lra_lo, lra_hi)) = (spec.plr_range, spec.lra_range);
    push("dynamics", 0.5 * band(plr, plr_lo, plr_hi, 12.0) + 0.5 * band(lra, lra_lo, lra_hi, 10.0), format!("peak-to-loudness {plr:.1} dB, loudness range {lra:.1} LU"), if lra < lra_lo { "more contrast between sections (breakdowns quieter, drops fuller)" } else if plr < plr_lo { "less limiting: the mix is squashed" } else { "control the level jumps between sections" });

    // Spectral balance: octave bands against the genre's tilt.
    let bands: Vec<f32> = listen::BANDS.iter().map(|hz| db(energy(&mid, &[Biquad::new(2, *hz, 1.41, rate)]))).collect();
    let top = bands.iter().cloned().fold(f32::MIN, f32::max);
    let devs: Vec<f32> = bands.iter().zip(spec.spectral_tilt).map(|(b, r)| b - top - r).collect();
    let err = devs.iter().map(|d| (d.abs() - 2.0).max(0.0)).sum::<f32>() / devs.len() as f32;
    let names = ["31", "63", "125", "250", "500", "1k", "2k", "4k", "8k", "16k"];
    let worst = devs.iter().enumerate().max_by(|a, b| a.1.abs().total_cmp(&b.1.abs())).map(|(i, d)| (names[i], *d)).unwrap_or(("", 0.0));
    let shape: Vec<String> = bands.iter().zip(names).map(|(b, n)| format!("{n}:{:.0}", b - top)).collect();
    let fix = format!("{} Hz is {:+.0} dB against the genre's tilt: {}", worst.0, worst.1, if worst.1 > 0.0 { "cut it (Eq, or a lower part / high-pass)" } else { "add energy there (a brighter sound, hats, air, or a part in that register)" });
    // A dark top (4k-16k well under the tilt) is the commonest fault: it
    // counts twice.
    let dark = devs[7..].iter().map(|d| (-d - DARK_GRACE_DB).max(0.0)).sum::<f32>() / 3.0;
    push("balance", 100.0 - 8.0 * err - 4.0 * dark, shape.join(" "), &fix);

    // Masking: kick against bass in the low end, the vocal against the rest
    // in its presence band.
    let hop = (0.05 * rate) as usize;
    let low = |x: &[f32]| frames(x, &[Biquad::new(1, 40.0, 0.71, rate), Biquad::new(0, 160.0, 0.71, rate)], hop);
    let presence = |x: &[f32]| frames(x, &[Biquad::new(1, 1000.0, 0.71, rate), Biquad::new(0, 4000.0, 0.71, rate)], hop);
    let mono = |s: &crate::render::Stem| -> Vec<f32> { s.left.iter().zip(&s.right).map(|(a, b)| 0.5 * (a + b)).collect() };
    let mut mask_scores = Vec::new();
    let mut mask_notes = Vec::new();
    let mut mask_fix = String::new();
    let unmet: Vec<&str> = [(spec.expects_drums && !has_drums, "drums"), (spec.expects_bass && !has_bass, "bass")].iter().filter(|(m, _)| *m).map(|(_, n)| *n).collect();
    if !unmet.is_empty() {
        mask_scores.push(MISSING);
        mask_notes.push(format!("no {} part", unmet.join(" or ")));
        mask_fix = format!("this genre carries {}: write it", unmet.join(" and "));
    }
    if let (Some(d), Some(b)) = (song.stem(Role::Drums), song.stem(Role::Bass)) {
        let (d, b) = (low(&mono(d)), low(&mono(b)));
        let floor = d.iter().chain(&b).cloned().fold(0.0, f64::max) * 1e-3;
        // While the kick's body sounds (its frames within 12 dB of its
        // loudest), how far the bass covers it: not at all 6 dB under it,
        // wholly 6 dB over.
        let body = d.iter().cloned().fold(0.0, f64::max) * 0.063;
        let hits: Vec<f32> = d.iter().zip(&b).filter(|(x, _)| **x > body && **x > floor).map(|(x, y)| ((db(*y) - db(*x) + 6.0) / 12.0).clamp(0.0, 1.0)).collect();
        let cover = hits.iter().sum::<f32>() / hits.len().max(1) as f32;
        let covered = hits.iter().filter(|c| **c > 0.0).count() as f32 / hits.len().max(1) as f32;
        // And which of the two owns the low end, each where it sounds.
        let level = |v: &[f64]| {
            let on: Vec<f64> = v.iter().copied().filter(|e| *e > floor).collect();
            db(on.iter().sum::<f64>() / on.len().max(1) as f64)
        };
        let lead = level(&b) - level(&d);
        mask_scores.push(clamp(100.0 - 110.0 * (cover - 0.1).max(0.0) - 8.0 * (lead - 4.0).max(0.0) - 3.0 * (-lead - 18.0).max(0.0)));
        mask_notes.push(format!("the bass is within 6 dB of the kick in {:.0}% of its hits; bass {lead:+.0} dB against the kick below 160 Hz", 100.0 * covered));
        mask_fix = if lead > 4.0 { "the bass dominates the kick: lower the bass or raise the kick" } else if lead < -18.0 { "the bass is buried under the kick: raise it" } else { "duck the bass under the kick (Duck 6-10 dB) or move bass notes off the kick" }.into();
    }
    if let Some(v) = song.stem(Role::Vocals) {
        let vocal = presence(&mono(v));
        let rest: Vec<f32> = song.stems.iter().filter(|s| s.role != Role::Vocals).fold(vec![0.0f32; mid.len()], |mut acc, s| {
            for (a, (x, y)) in acc.iter_mut().zip(s.left.iter().zip(&s.right)) {
                *a += 0.5 * (x + y);
            }
            acc
        });
        let rest = presence(&rest);
        let floor = vocal.iter().cloned().fold(0.0, f64::max) * 1e-2;
        let mut ratios: Vec<f32> = vocal.iter().zip(&rest).filter(|(v, _)| **v > floor).map(|(v, r)| db(*v) - db(*r)).collect();
        ratios.sort_by(f32::total_cmp);
        if let Some(m) = ratios.get(ratios.len() / 2) {
            mask_scores.push(70.0 + 6.0 * m);
            mask_notes.push(format!("the vocal sits {m:+.1} dB over the rest at 1-4 kHz"));
            if *m < 3.0 {
                mask_fix = "carve 1-4 kHz out of pads and leads under the vocal, or lift the vocal".into();
            }
        }
    }
    if !mask_scores.is_empty() {
        push("masking", mask_scores.iter().sum::<f32>() / mask_scores.len() as f32, mask_notes.join("; "), &mask_fix);
    }

    // Stereo: the low end mono, the rest wide but not hollow.
    let lp = [Biquad::new(0, 150.0, 0.71, rate), Biquad::new(0, 150.0, 0.71, rate)];
    let hp = [Biquad::new(1, 150.0, 0.71, rate), Biquad::new(1, 150.0, 0.71, rate)];
    let low_ratio = db(energy(&side, &lp)) - db(energy(&mid, &lp));
    if spec.expects_low_mono {
        push("low_mono", 100.0 - 5.0 * (low_ratio + 20.0).max(0.0), format!("side {low_ratio:.0} dB under mid below 150 Hz"), "keep bass and kick mono: Width bass_mono 120-150 on the master, no spread on sub or bass");
    }
    let width_ratio = db(energy(&side, &hp)) - db(energy(&mid, &hp));
    let (narrow, wide) = spec.width_range;
    push("width", band(width_ratio, narrow, wide, 5.0), format!("side {width_ratio:.0} dB against mid above 150 Hz"), if width_ratio < narrow { "widen pads, hats and returns (Width, pan, chorus)" } else { "too wide: narrow the leads and the vocal, centre the core" });

    // Groove: a grid the beat detector locks onto, at the written tempo,
    // and drums that breathe (velocity varies).
    let env = makepad_beat::onset::Envelopes::from_mono(&mid, rate as f64);
    let beat = makepad_beat::offline::analyze_envelopes(&env, mid.len() as f64 / rate as f64, makepad_beat::OfflineOptions::default());
    let drums: Vec<&Played> = mix.played.iter().filter(|p| role(p) == Role::Drums).collect();
    if !drums.is_empty() {
        let found = beat.grid.bpm;
        let ratio = [0.5, 1.0, 2.0].iter().map(|k| (found * k / mix.bpm - 1.0).abs()).fold(f64::MAX, f64::min) as f32;
        let conf = beat.grid.confidence;
        let (spread, flat) = velocity_spread(&drums, bar);
        // Off the beat: the "&" and the 16ths, swung or straight.
        let share = |f: &dyn Fn(f64) -> bool| drums.iter().filter(|p| f(p.beat.rem_euclid(1.0))).count() as f32 / drums.len() as f32;
        let and = share(&|f| (f - 0.5).abs() < 0.1);
        let sixteenths = share(&|f| (0.15..0.4).contains(&f) || (0.6..0.85).contains(&f));
        let s = 40.0 * (conf / 0.6).min(1.0) + 30.0 * (1.0 - ratio * 20.0).max(0.0) + 20.0 * (spread / 0.1).min(1.0) + 10.0 * ((and + sixteenths) / 0.25).min(1.0);
        // One machine-gun lane spoils the groove however the others vary.
        let s = if flat.is_empty() { s } else { s.min(60.0) };
        let value = format!("grid {found:.1} bpm (written {:.1}), confidence {conf:.2}; drum velocity spread {spread:.2}; {:.0}% of hits on the &, {:.0}% on 16ths{}", mix.bpm, 100.0 * and, 100.0 * sixteenths, if flat.is_empty() { String::new() } else { format!("; machine-gun {}", flat.join(", ")) });
        let fix = if !flat.is_empty() {
            format!("vary the velocity of {}: accent the beats, ghost the rest (0.25-0.6)", flat.join(", "))
        } else if spread < 0.1 {
            "vary drum velocities: accents, ghost notes 0.2-0.35".into()
        } else {
            "a steadier, clearer drum grid (kick on the beat, hats with an accent pattern)".into()
        };
        push("groove", s, value, &fix);
    } else if spec.expects_drums {
        push("groove", MISSING, "no drums".into(), "this genre carries drums: write a kit part");
    }

    // Harmony: key or mode, clashes, low thirds, motion and voice leading.
    let pitched: Vec<&Played> = mix.played.iter().filter(|p| !p.hit && role(p) != Role::Drums).collect();
    if pitched.len() >= 8 {
        let h = harmony(&pitched, bar, &is_bass);
        let clashes = listen::clashes(&pitched, &is_bass);
        let clash = clash_share(&clashes, &pitched);
        let held = h.static_bars >= spec.static_bars && !opts.hypnotic;
        let jumps = h.voice_move.map_or(0.0, |m| (5.0 * (m - 3.0)).clamp(0.0, 15.0));
        let s = band(h.in_key, 0.9, 1.0, 300.0) - 300.0 * clash - 200.0 * h.low_thirds - if held { 25.0 } else { 0.0 } - jumps;
        let worst = clashes.iter().max_by(|a, b| a.beats.total_cmp(&b.beats));
        let at = |c: &Clash| format!("bar {}: `{}` against `{}`", bar_of(c.beat) + 1, c.loop_a, c.loop_b);
        let value = format!(
            "{}: {:.0}% of the note time in key; {:.1}% clashing{}; {:.1}% thirds below C3; longest unchanged chord {} bars{}",
            h.key, 100.0 * h.in_key, 100.0 * clash, worst.map_or(String::new(), |c| format!(" ({})", at(c))), 100.0 * h.low_thirds, h.static_bars,
            h.voice_move.map_or(String::new(), |m| format!("; chord voices move {m:.1} semitones"))
        );
        let fix = if h.low_thirds > 0.01 {
            "only roots and fifths below C3".to_string()
        } else if clash > 0.01 {
            format!("no semitone, minor ninth or flat ninth over the bass: fix {}", worst.map_or(String::new(), at))
        } else if held {
            format!("the harmony holds one chord for {} bars: move it every 2-8 bars", h.static_bars)
        } else if jumps > 0.0 {
            "voice-lead the chords: keep common tones, move each voice to the nearest note".to_string()
        } else {
            "keep to the key or mode (borrowed chords are fine, stray notes are not)".to_string()
        };
        push("harmony", s, value, &fix);
    } else if spec.expects_bass || spec.expects_melody {
        push("harmony", MISSING, format!("{} pitched notes: no harmony to speak of", pitched.len()), "write the bass, chords or lead this genre carries");
    }

    // Melody: a hook that returns, breathes, has rhythm and lands on the chord.
    if let Some((name, notes)) = lead_line(song) {
        let m = melody(&notes, &pitched, &name, bar);
        // Material returns, within a phrase or as whole phrases.
        let returns = m.within.max(1.0 - m.unique as f32 / m.phrases.max(1) as f32);
        let hook = if m.unique == 1 && m.phrases >= 8 { 70.0 } else if m.within > 0.75 { band(m.within, 0.0, 0.75, 200.0) } else { band(returns, 0.3, 1.0, 250.0) };
        let breath = if m.breath <= 0.0 { 0.0 } else { band(m.breath, 0.08, 0.6, 700.0) };
        let rhythm = [0.0, 30.0, 70.0, 100.0][m.rhythms.min(3)];
        let chord = m.on_chord.map_or(100.0, |c| band(c, 0.6, 1.0, 200.0));
        let s = 0.2 * hook + 0.15 * band(m.range as f32, 5.0, 19.0, 8.0) + 0.1 * band(m.pitch_classes as f32, 4.0, 9.0, 15.0) + 0.25 * breath + 0.15 * rhythm + 0.15 * chord;
        let value = format!(
            "lead `{name}`: {} distinct 4-bar phrases of {}, {:.0}% of 4-note shapes repeat, range {} semitones, {} pitch classes, rests {:.0}%, {} rhythm values{}",
            m.unique, m.phrases, 100.0 * m.within, m.range, m.pitch_classes, 100.0 * m.breath, m.rhythms,
            m.on_chord.map_or(String::new(), |c| format!(", {:.0}% of on-beat notes in the chord", 100.0 * c))
        );
        let fix = if m.breath < 0.08 {
            "let the lead breathe: end each phrase with a rest of a beat or more"
        } else if rhythm < 100.0 {
            "mix note lengths: long notes against short ones"
        } else if chord < 70.0 {
            "land the notes on the beat on tones of the chord"
        } else if returns < 0.3 {
            "a 1-2 bar motif repeated with variation: the lead wanders"
        } else if hook < 85.0 {
            "vary the hook every 4th bar: it repeats too exactly"
        } else {
            "keep the lead within a tenth or so"
        };
        push("melody", s, value, fix);
    } else if spec.expects_melody {
        push("melody", MISSING, "no lead line".into(), "write a hook: a short motif on a lead, with rests");
    }

    // Stagnation: bars that come round unchanged in notes, level and tone.
    if bars >= 16 {
        let bar_frames = (mix.seconds_at(bar) * rate as f64) as usize;
        let tone = listen::bar_tone(&mid, rate, bar_frames);
        let (from, run) = stagnation(&mix.played, &tone, bar);
        // A genre may hold longer; past it every bar costs.
        let allowed = spec.static_bars.max(16) - 4;
        push(
            "evolution",
            100.0 - 4.0 * run.saturating_sub(allowed) as f32,
            if run > 1 { format!("bars {}-{} repeat unchanged ({run} bars)", from + 1, from + run) } else { "every few bars something changes".into() },
            &format!("at bar {}: add or drop a part, open a filter, vary the pattern or write a fill", from + allowed.min(run) + 1),
        );
    }
    // Parts written and not heard.
    let buried: Vec<String> = song.loop_levels.iter().filter(|(_, db)| *db < -30.0)
        .map(|(name, db)| if *db < -90.0 { format!("`{name}` is silent") } else { format!("`{name}` sits {:.0} dB under the mix", -db) }).collect();
    if !buried.is_empty() {
        push("parts", 30.0, buried.join(", "), "raise the buried loops to within 25 dB of the mix, or remove them");
    }

    // The arrangement: loudness per section.
    let kl = loudness::k_weighted(l, rate as f64);
    let kr = loudness::k_weighted(r, rate as f64);
    let mut spans = Vec::new();
    for (i, (start, name)) in mix.sections.iter().enumerate() {
        let end = mix.sections.get(i + 1).map_or(mix.seconds(), |(b, _)| mix.seconds_at(*b));
        let a = mix.seconds_at(*start);
        if end - a >= 1.5 {
            spans.push((name.clone(), a, end, loudness::span_lufs(&kl, &kr, rate as f64, (a * rate as f64) as usize, (end * rate as f64) as usize) as f32, i));
        }
    }
    if spans.len() >= 2 {
        let peak = spans.iter().cloned().fold(None::<(String, f64, f64, f32, usize)>, |m, s| if m.as_ref().is_none_or(|m| s.3 > m.3) { Some(s) } else { m }).unwrap();
        let low = spans.iter().map(|s| s.3).fold(f32::MAX, f32::min);
        let contrast = peak.3 - low;
        let late = (peak.1 / mix.seconds()) as f32;
        let first = spans[0].3;
        let last = spans[spans.len() - 1].3;
        let s = 0.5 * clamp(contrast / 6.0 * 100.0) + 0.2 * if late >= 0.2 { 100.0 } else { 30.0 } + 0.15 * clamp((peak.3 - first) / 3.0 * 100.0) + 0.15 * clamp((peak.3 - last) / 2.0 * 100.0);
        let curve: Vec<String> = spans.iter().map(|s| format!("{} {:.0}", s.0, s.3)).collect();
        push("energy", s, format!("{} (LUFS per section; contrast {contrast:.1} LU, peak in {})", curve.join(" · "), peak.0), if contrast < 6.0 { "more contrast: thin the intro and breakdowns (no kick, no sub), make the peak fuller" } else { "start smaller and end lower than the peak" });
        // Transitions: something changes at every boundary, a fill or a
        // level step leads into it.
        let bar = mix.beats_per_bar;
        let mut points = Vec::new();
        for (i, w) in mix.sections.windows(2).enumerate() {
            let (b0, b1) = (w[0].0, w[1].0);
            let into = drums.iter().filter(|p| p.beat >= b1 - bar && p.beat < b1).count() as f32;
            let before = drums.iter().filter(|p| p.beat >= b0 && p.beat < b1 - bar).count() as f32 / (((b1 - b0) / bar - 1.0).max(1.0) as f32);
            let fill = into > before * 1.25 || (before > 0.0 && into < before * 0.5);
            // By occurrence: a section name comes back with other levels.
            let level = |i: usize| spans.iter().find(|s| s.4 == i).map(|s| s.3);
            let (la, lb) = (level(i), level(i + 1));
            let step = matches!((la, lb), (Some(a), Some(b)) if (a - b).abs() >= 1.5);
            let changed = song.doc.sections.iter().find(|s| s.name == w[0].1).map(|s| &s.loops) != song.doc.sections.iter().find(|s| s.name == w[1].1).map(|s| &s.loops);
            points.push(0.5 * (fill as u8 as f32) + 0.25 * (step as u8 as f32) + 0.25 * (changed as u8 as f32));
        }
        if !points.is_empty() {
            let s = 100.0 * points.iter().sum::<f32>() / points.len() as f32;
            push("transitions", s, format!("{} boundaries, {:.0}% marked (a fill or drop-out into it, a level step, a change of parts)", points.len(), s), "lead into each section: a fill, a riser, a 1-beat drop-out, a crash on the downbeat");
        }
    } else if bars >= 16 && !matches!(opts.genre, GenreProfile::Ambient | GenreProfile::ClassicalPiano) {
        for key in ["energy", "transitions"] {
            push(key, MISSING, format!("{bars} bars in one section"), "arrange sections: an intro, a build, a peak, a breakdown, an ending");
        }
    }

    // The sung lead's pitch.
    if let Some((name, dry)) = &song.lead_vocal {
        let mut notes: Vec<&Played> = mix.played.iter().filter(|p| &p.loop_name == name && !p.hit).collect();
        notes.sort_by(|a, b| a.beat.total_cmp(&b.beat));
        let targets: Vec<makepad_score_voice::tuning::TargetNote> = notes
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let end = (p.beat + p.dur as f64).min(notes.get(i + 1).map_or(f64::INFINITY, |n| n.beat));
                makepad_score_voice::tuning::TargetNote { start: mix.seconds_at(p.beat) as f32, end: mix.seconds_at(end) as f32, note: p.note }
            })
            .filter(|t| t.end - t.start >= 0.15)
            .collect();
        let reports = makepad_score_voice::tuning::report(dry, rate, &targets, 30.0);
        let mut cents: Vec<f32> = reports.iter().map(|r| r.centre.abs()).filter(|c| c.is_finite()).collect();
        cents.sort_by(f32::total_cmp);
        if let Some(med) = cents.get(cents.len() / 2) {
            let within = cents.iter().filter(|c| **c <= 25.0).count() as f32 / cents.len() as f32;
            push("vocal_pitch", 0.5 * (100.0 - 2.5 * (med - 8.0).max(0.0)) + 0.5 * 100.0 * within, format!("`{name}`: median {med:.0} cents off, {:.0}% of {} notes within 25 cents", 100.0 * within, cents.len()), "shorter notes and smaller leaps sing in tune; keep the line in the singer's range");
        }
    }
    Card { metrics }
}

/// The drum lanes' velocity spread, and the dense lanes that have none. A
/// lane is one slot of one loop, so a flat hat cannot hide behind the kick.
fn velocity_spread(drums: &[&Played], bar: f64) -> (f32, Vec<String>) {
    let mut lanes: std::collections::BTreeMap<(&str, i32), Vec<&Played>> = Default::default();
    for p in drums {
        lanes.entry((&p.loop_name, p.note.round() as i32)).or_default().push(p);
    }
    let sd = |v: &[&Played]| {
        let mean = v.iter().map(|p| p.vel).sum::<f32>() / v.len() as f32;
        (v.iter().map(|p| (p.vel - mean).powi(2)).sum::<f32>() / v.len() as f32).sqrt()
    };
    let mut flat = Vec::new();
    let mut dense = Vec::new();
    for ((name, slot), hits) in &lanes {
        // Dense: most bars it plays in hold six hits or more (8ths and up).
        let bars: BTreeSet<i64> = hits.iter().map(|p| (p.beat / bar).floor() as i64).collect();
        if hits.len() >= 8 && hits.len() as f64 / bars.len() as f64 >= 1.5 * bar {
            let spread = sd(hits);
            dense.push(spread);
            if spread < 0.04 {
                let slot = makepad_score_player::presets::DRUM_SLOTS.get(*slot as usize).copied().unwrap_or("?");
                flat.push(format!("`{name}` {slot}"));
            }
        }
    }
    // Without a dense lane, the kit as a whole.
    (dense.iter().copied().reduce(f32::min).unwrap_or_else(|| sd(drums)), flat)
}

const MAJOR: [f32; 12] = [6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88];
const MINOR: [f32; 12] = [6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17];
const NOTE: [&str; 12] = ["C", "C#", "D", "Eb", "E", "F", "F#", "G", "Ab", "A", "Bb", "B"];

/// The scales a song may be in, and the profile that hears each one's tonic.
const SCALES: [(&str, [usize; 7], bool); 7] = [
    ("major", [0, 2, 4, 5, 7, 9, 11], false),
    ("minor", [0, 2, 3, 5, 7, 8, 10], true),
    ("harmonic minor", [0, 2, 3, 5, 7, 8, 11], true),
    ("dorian", [0, 2, 3, 5, 7, 9, 10], true),
    ("phrygian", [0, 1, 3, 5, 7, 8, 10], true),
    ("lydian", [0, 2, 4, 6, 7, 9, 11], false),
    ("mixolydian", [0, 2, 4, 5, 7, 9, 10], false),
];

struct Harmony {
    key: String,
    /// The share of note time in that scale.
    in_key: f32,
    low_thirds: f32,
    /// The longest run of bars with the same bass root and chord.
    static_bars: usize,
    /// How far each voice moves between a loop's chords (semitones).
    voice_move: Option<f32>,
}

fn harmony(notes: &[&Played], bar: f64, is_bass: &dyn Fn(&str) -> bool) -> Harmony {
    let mut hist = [0.0f32; 12];
    // The bass weighs again in where home is.
    let mut home = [0.0f32; 12];
    for p in notes {
        let pc = (p.note.round() as i32).rem_euclid(12) as usize;
        let weight = p.dur.max(0.05) * p.vel.max(0.1);
        hist[pc] += weight;
        home[pc] += if is_bass(&p.loop_name) { 2.0 * weight } else { weight };
    }
    let corr = |profile: &[f32; 12], root: usize| {
        let mh = home.iter().sum::<f32>() / 12.0;
        let mp = profile.iter().sum::<f32>() / 12.0;
        let (mut n, mut a, mut b) = (0.0, 0.0, 0.0);
        for i in 0..12 {
            let (x, y) = (home[(i + root) % 12] - mh, profile[i] - mp);
            n += x * y;
            a += x * x;
            b += y * y;
        }
        n / (a * b).sqrt().max(1e-9)
    };
    let total = hist.iter().sum::<f32>().max(1e-9);
    // The scale that holds most of the notes; between equals (modes of one
    // set of notes) the one whose tonic the profile hears.
    let mut best = (f32::MIN, 0.0f32, 0usize, "");
    for root in 0..12 {
        for (name, degrees, minor) in SCALES {
            let inside = degrees.iter().map(|d| hist[(root + d) % 12]).sum::<f32>() / total;
            let score = inside + 0.1 * corr(if minor { &MINOR } else { &MAJOR }, root);
            if score > best.0 {
                best = (score, inside, root, name);
            }
        }
    }
    let (_, in_key, root, scale) = best;

    let mut sorted: Vec<&Played> = notes.to_vec();
    sorted.sort_by(|a, b| a.beat.total_cmp(&b.beat));
    let (mut thirds, mut time) = (0.0f64, 0.0f64);
    for (i, a) in sorted.iter().enumerate() {
        let a_end = a.beat + a.dur as f64;
        time += a.dur as f64;
        for b in sorted[i + 1..].iter().take_while(|b| b.beat < a_end) {
            if b.loop_name == a.loop_name && (b.beat - a.beat).abs() > 1e-6 {
                continue;
            }
            let overlap = a_end.min(b.beat + b.dur as f64) - b.beat;
            let apart = (a.note - b.note).abs().round() as i32;
            if overlap >= 0.25 && (apart == 3 || apart == 4) && a.note.max(b.note) < 48.0 {
                thirds += overlap;
            }
        }
    }

    // Each loop's chords: three or more notes struck together.
    let mut struck: std::collections::BTreeMap<&str, Vec<(f64, Vec<f32>)>> = Default::default();
    for p in &sorted {
        let line = struck.entry(&p.loop_name).or_default();
        match line.last_mut() {
            Some((beat, notes)) if (*beat - p.beat).abs() < 1e-6 => notes.push(p.note),
            _ => line.push((p.beat, vec![p.note])),
        }
    }
    let mut moves = Vec::new();
    for line in struck.values() {
        let chords: Vec<&Vec<f32>> = line.iter().filter(|(_, n)| n.len() >= 3).map(|(_, n)| n).collect();
        for pair in chords.windows(2) {
            let step = pair[1].iter().map(|n| pair[0].iter().map(|m| (n - m).abs()).fold(f32::MAX, f32::min)).sum::<f32>() / pair[1].len() as f32;
            if step > 0.0 {
                moves.push(step);
            }
        }
    }
    let voice_move = (!moves.is_empty()).then(|| moves.iter().sum::<f32>() / moves.len() as f32);

    // Each bar's chord: the bass's main pitch and the chord loops' notes (a
    // lead's passing notes are not a chord change). Without either, all notes.
    let chordal: BTreeSet<&str> = struck.iter().filter(|(_, line)| line.iter().any(|(_, n)| n.len() >= 2)).map(|(name, _)| *name).collect();
    let harmonic = |name: &str| is_bass(name) || chordal.contains(name);
    let any = sorted.iter().any(|p| harmonic(&p.loop_name));
    let mut bar_notes: std::collections::BTreeMap<i64, ([f32; 12], u16)> = Default::default();
    for p in sorted.iter().filter(|p| !any || harmonic(&p.loop_name)) {
        let pc = (p.note.round() as i32).rem_euclid(12) as usize;
        let end = p.beat + (p.dur as f64).max(0.05);
        for at in (p.beat / bar).floor() as i64..=((end - 0.05) / bar).floor() as i64 {
            let entry = bar_notes.entry(at).or_default();
            if is_bass(&p.loop_name) {
                entry.0[pc] += p.dur.max(0.05);
            } else {
                entry.1 |= 1 << pc;
            }
        }
    }
    let (mut static_bars, mut run, mut last) = (0, 0, None);
    for (at, (bass, chord)) in bar_notes {
        let main = (0..12).filter(|i| bass[*i] > 0.0).max_by(|a, b| bass[*a].total_cmp(&bass[*b]));
        let now = (main, chord);
        run = match last {
            Some((before, was)) if before + 1 == at && was == now => run + 1,
            _ => 1,
        };
        static_bars = static_bars.max(run);
        last = Some((at, now));
    }
    Harmony { key: format!("{} {scale}", NOTE[root]), in_key, low_thirds: (thirds / time.max(1e-9)) as f32, static_bars, voice_move }
}

/// The share of the sounding time in which some pair of notes clashes.
fn clash_share(clashes: &[Clash], notes: &[&Played]) -> f32 {
    let union = |mut spans: Vec<(f64, f64)>| {
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (mut total, mut end) = (0.0, f64::MIN);
        for (a, b) in spans {
            total += (b - a.max(end)).max(0.0);
            end = end.max(b);
        }
        total
    };
    let sounding = union(notes.iter().map(|p| (p.beat, p.beat + p.dur as f64)).collect());
    (union(clashes.iter().map(|c| (c.beat, c.beat + c.beats)).collect()) / sounding.max(1e-9)) as f32
}

/// The lead: the sung lead, else the highest mostly-monophonic part with
/// enough notes; one note per onset (the top of a chord), in time order.
fn lead_line(song: &Song) -> Option<(String, Vec<&Played>)> {
    let notes_of = |name: &str| -> Vec<&Played> {
        let mut v: Vec<&Played> = song.mix.played.iter().filter(|p| p.loop_name == name && !p.hit).collect();
        v.sort_by(|a, b| a.beat.total_cmp(&b.beat));
        v
    };
    let pick = |name: &str| {
        let mut line: Vec<&Played> = Vec::new();
        for p in notes_of(name) {
            match line.last_mut() {
                Some(last) if (last.beat - p.beat).abs() < 1e-6 => {
                    if p.note > last.note {
                        *last = p;
                    }
                }
                _ => line.push(p),
            }
        }
        line
    };
    if let Some((name, _)) = &song.lead_vocal {
        return Some((name.clone(), pick(name)));
    }
    song.roles
        .iter()
        .filter(|(_, r)| *r == Role::Other || *r == Role::Vocals)
        .filter_map(|(name, _)| {
            let all = notes_of(name);
            let line = pick(name);
            let poly = all.len() as f32 / line.len().max(1) as f32;
            (line.len() >= 8 && poly <= 1.3).then(|| (name.clone(), line.iter().map(|p| p.note).sum::<f32>() / line.len() as f32, line))
        })
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(name, _, notes)| (name, notes))
}

struct Melody {
    /// 4-bar phrases the lead plays, and how many differ.
    phrases: usize,
    unique: usize,
    /// The share of 4-note interval shapes heard before, over the distinct
    /// phrases only (a loop played again adds nothing).
    within: f32,
    range: i32,
    pitch_classes: usize,
    /// The share of the phrases' time in rests of 3/8 beat or more.
    breath: f32,
    /// Note spacings that each make up a twentieth of the line or more.
    rhythms: usize,
    /// The share of on-beat notes that the other parts' notes support.
    on_chord: Option<f32>,
}

fn melody(line: &[&Played], pitched: &[&Played], lead: &str, bar: f64) -> Melody {
    const BARS: f64 = 4.0;
    let span = BARS * bar;
    let ticks = |beats: f64| (beats * 12.0).round() as i64;
    let mut phrases: std::collections::BTreeMap<i64, Vec<&Played>> = Default::default();
    for p in line {
        phrases.entry((p.beat / span).floor() as i64).or_default().push(p);
    }
    let mut seen = std::collections::HashSet::new();
    let distinct: Vec<(i64, &Vec<&Played>)> = phrases.iter().filter(|(at, notes)| {
        seen.insert(notes.iter().map(|p| (ticks(p.beat - **at as f64 * span), p.note.round() as i32)).collect::<Vec<_>>())
    }).map(|(at, notes)| (*at, notes)).collect();
    let mut grams = std::collections::HashSet::new();
    let (mut shapes, mut repeated, mut rest, mut gaps) = (0usize, 0usize, 0.0f64, Vec::new());
    for (at, notes) in &distinct {
        let intervals: Vec<i32> = notes.windows(2).map(|w| (w[1].note - w[0].note).round() as i32).collect();
        for gram in intervals.windows(3) {
            shapes += 1;
            repeated += usize::from(!grams.insert(gram.to_vec()));
        }
        let start = *at as f64 * span;
        let mut until = start;
        for p in notes.iter() {
            if p.beat - until >= 0.375 {
                rest += p.beat - until;
            }
            until = until.max(p.beat + p.dur as f64);
        }
        if start + span - until >= 0.375 {
            rest += start + span - until;
        }
        gaps.extend(notes.windows(2).map(|w| ticks(w[1].beat - w[0].beat)));
    }
    let rhythms = gaps.iter().collect::<BTreeSet<_>>().into_iter().filter(|g| gaps.iter().filter(|h| h == g).count() * 20 >= gaps.len()).count();
    let (mut on_beat, mut supported) = (0, 0);
    for p in line.iter().filter(|p| (p.beat - p.beat.round()).abs() < 0.05) {
        let under: Vec<&&Played> = pitched.iter().filter(|o| o.loop_name != lead && o.beat <= p.beat + 1e-6 && o.beat + o.dur as f64 > p.beat + 1e-6).collect();
        let Some(low) = under.iter().map(|o| o.note.round() as i32).min() else { continue };
        let note = p.note.round() as i32;
        on_beat += 1;
        // A tone the others sound, or a third, fifth or seventh over their lowest.
        supported += usize::from(under.iter().any(|o| (o.note.round() as i32 - note).rem_euclid(12) == 0) || matches!((note - low).rem_euclid(12), 0 | 3 | 4 | 7 | 10));
    }
    let lo = line.iter().map(|p| p.note).fold(f32::MAX, f32::min);
    let hi = line.iter().map(|p| p.note).fold(f32::MIN, f32::max);
    Melody {
        phrases: phrases.len(),
        unique: distinct.len(),
        within: repeated as f32 / shapes.max(1) as f32,
        range: (hi - lo).round() as i32,
        pitch_classes: line.iter().map(|p| (p.note.round() as i32).rem_euclid(12)).collect::<BTreeSet<_>>().len(),
        breath: (rest / (distinct.len().max(1) as f64 * span)) as f32,
        rhythms,
        on_chord: (on_beat > 0).then(|| supported as f32 / on_beat as f32),
    }
}

/// The longest run of bars that only repeat the bar 1, 2 or 4 before them,
/// in notes, level and brightness: (first bar, bars).
fn stagnation(played: &[Played], tone: &[(f32, f32)], bar: f64) -> (usize, usize) {
    let mut notes: Vec<Vec<(&str, i64, i32)>> = vec![Vec::new(); tone.len()];
    for p in played {
        let at = (p.beat / bar).floor().max(0.0) as usize;
        if let Some(list) = notes.get_mut(at) {
            list.push((&p.loop_name, ((p.beat - at as f64 * bar) * 12.0).round() as i64, p.note.round() as i32));
        }
    }
    notes.iter_mut().for_each(|list| list.sort());
    let mut best = (0, 0);
    for period in [1usize, 2, 4] {
        let mut run = 0;
        for i in period..tone.len() {
            let (a, b) = (tone[i], tone[i - period]);
            let same = !notes[i].is_empty() && notes[i] == notes[i - period] && (a.0 - b.0).abs() < 1.5 && (a.1 - b.1).abs() <= 0.1 * a.1.max(b.1);
            run = if same { run + 1 } else { 0 };
            // The bars it repeats belong to the run.
            if run > 0 && run + period > best.1 {
                best = (i + 1 - run - period, run + period);
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::render_song;
    use makepad_score_live::{PrepareControl, RenderOpts};

    fn render(src: &str, seconds: f64) -> Song {
        render_song(src, &RenderOpts { seconds: Some(seconds), ..RenderOpts::default() }, true, &PrepareControl::default()).unwrap()
    }

    const DUCKED: &str = "use mod.score.*\nlet clock = Clock{bpm: 120}\nlet kit = Drums{kit: @analog_hybrid}\nlet b = Synth{preset: @sub}\nlet kick = Loop{play: kit hits: \"x...x...x...x...\" amp: 0.9}\nlet bass = Loop{play: b beats: 4 amp: 0.5 code: fn(i) { play(@a1, {dur: 3.9}) sleep(4) }}\nlet pump = Duck{in: [bass] key: kick depth: 12 release: 0.2}\nScore{clock kit b kick bass pump}\n";

    #[test]
    fn a_ducked_bass_scores_better_on_masking_and_the_stems_are_the_mix() {
        let ducked = render(DUCKED, 4.0);
        let open = render(&DUCKED.replace("let pump = Duck{in: [bass] key: kick depth: 12 release: 0.2}\n", "").replace("bass pump}", "bass}"), 4.0);
        let masking = |song: &Song| score(song, &Opts::default()).get("masking").unwrap().clone();
        let (a, b) = (masking(&ducked), masking(&open));
        assert!(a.score > b.score, "ducked {a:?}, open {b:?}");
        // Nothing is shared here, so the two stems add up to the mix.
        let (d, s) = (ducked.stem(Role::Drums).unwrap(), ducked.stem(Role::Bass).unwrap());
        let off = (0..ducked.mix.left.len()).map(|i| (d.left[i] + s.left[i] - ducked.mix.left[i]).abs()).fold(0.0, f32::max);
        assert!(off < 0.01, "stems against the mix: {off}");
        assert_eq!(ducked.loop_levels.len(), 2);
    }

    /// A rendered stand-in whose audio and notes a test then writes itself.
    fn stage(roles: &[(&str, Role)], played: Vec<Played>) -> Song {
        let mut song = render("use mod.score.*\nlet clock = Clock{bpm: 120}\nScore{clock}\n", 0.1);
        song.roles = roles.iter().map(|(n, r)| (n.to_string(), *r)).collect();
        song.mix.played = played;
        song
    }

    fn tone(song: &mut Song, seconds: f64, amp: &dyn Fn(f64) -> f32) {
        let rate = song.mix.rate as f64;
        let x: Vec<f32> = (0..(seconds * rate) as usize).map(|i| {
            let t = i as f64 / rate;
            amp(t) * (t * 1000.0 * std::f64::consts::TAU).sin() as f32
        }).collect();
        song.mix.left = x.clone();
        song.mix.right = x;
    }

    fn note(name: &str, beat: f64, note: f32, dur: f32) -> Played {
        Played { beat, loop_name: name.into(), note, vel: 0.8, dur, hit: false }
    }

    fn hit(name: &str, beat: f64, slot: f32, vel: f32) -> Played {
        Played { beat, loop_name: name.into(), note: slot, vel, dur: 0.1, hit: true }
    }

    #[test]
    fn each_genre_aims_at_its_own_loudness() {
        let mut song = stage(&[], Vec::new());
        tone(&mut song, 4.0, &|_| 0.141);
        let loudness = |genre| score(&song, &Opts::for_genre(genre)).get("loudness").unwrap().score;
        assert_eq!(loudness(GenreProfile::Ambient), 100.0);
        assert!(loudness(GenreProfile::ClubEdm) < 15.0);
        // Ambient asks for no drums or bass; a club track without them pays.
        let ambient = score(&song, &Opts::for_genre(GenreProfile::Ambient));
        assert!(ambient.get("groove").is_none() && ambient.get("masking").is_none(), "{ambient:?}");
        let club = score(&song, &Opts::default());
        for key in ["groove", "masking", "melody", "harmony"] {
            assert_eq!(club.get(key).map(|m| m.score), Some(MISSING), "{key}");
        }
        assert_eq!(GenreProfile::infer("warm lo-fi beats"), GenreProfile::HipHopLofi);
        assert_eq!(GenreProfile::infer("dark ambient drone"), GenreProfile::Ambient);
        assert_eq!(GenreProfile::infer("solo piano nocturne"), GenreProfile::ClassicalPiano);
        assert_eq!(GenreProfile::infer("8-bit adventure"), GenreProfile::Chiptune);
        assert_eq!(GenreProfile::infer("indie folk band"), GenreProfile::AcousticBand);
        assert_eq!(GenreProfile::infer("peak time techno"), GenreProfile::ClubEdm);
        assert!(Opts::for_style("minimal techno").hypnotic);
        assert!(score(&song, &Opts::for_style("techno")).get("melody").is_none());
    }

    #[test]
    fn offbeat_hats_count_and_a_flat_hat_lane_cannot_hide() {
        let mut played = Vec::new();
        for bar in 0..4 {
            for step in 0..4 {
                let at = (bar * 4 + step) as f64;
                played.push(hit("kit", at, 0.0, if step == 0 { 1.0 } else { 0.5 }));
                for k in 0..4 {
                    played.push(hit("kit", at + k as f64 * 0.25, 3.0, 1.0));
                }
            }
        }
        let mut song = stage(&[("kit", Role::Drums)], played);
        tone(&mut song, 8.0, &|_| 0.2);
        let groove = score(&song, &Opts::default()).get("groove").unwrap().clone();
        assert!(groove.value.contains("20% of hits on the &, 40% on 16ths"), "{}", groove.value);
        assert!(groove.value.contains("machine-gun `kit` hat") && groove.score <= 60.0 && groove.fix.contains("`kit` hat"), "{groove:?}");
        // The same lane with accents passes; the steady kick was never the problem.
        for p in song.mix.played.iter_mut().filter(|p| p.note == 3.0) {
            p.vel = if p.beat.fract() == 0.0 { 0.8 } else { 0.35 };
        }
        let groove = score(&song, &Opts::default()).get("groove").unwrap().clone();
        assert!(!groove.value.contains("machine-gun"), "{groove:?}");
    }

    #[test]
    fn modes_are_keys_and_a_flat_ninth_is_a_clash() {
        let mode = |root: f32, steps: [f32; 7]| {
            let mut notes = vec![note("bass", 0.0, root - 24.0, 8.0)];
            notes.extend(steps.iter().enumerate().map(|(i, s)| note("lead", i as f64, root + s, 1.0)));
            let refs: Vec<&Played> = notes.iter().collect();
            let h = harmony(&refs, 4.0, &|n| n == "bass");
            (h.key, h.in_key)
        };
        assert_eq!(mode(62.0, [0.0, 2.0, 3.0, 5.0, 7.0, 9.0, 10.0]), ("D dorian".into(), 1.0));
        assert_eq!(mode(64.0, [0.0, 1.0, 3.0, 5.0, 7.0, 8.0, 10.0]), ("E phrygian".into(), 1.0));
        assert_eq!(mode(65.0, [0.0, 2.0, 4.0, 6.0, 7.0, 9.0, 11.0]), ("F lydian".into(), 1.0));
        // A C bass under a Db two octaves up, and a minor ninth between two parts.
        let notes = [note("bass", 0.0, 36.0, 2.0), note("pad", 0.0, 61.0, 2.0), note("keys", 4.0, 60.0, 1.0), note("lead", 4.0, 73.0, 1.0), note("pad", 8.0, 60.0, 1.0), note("lead", 8.0, 67.0, 1.0)];
        let refs: Vec<&Played> = notes.iter().collect();
        let found = listen::clashes(&refs, &|n| n == "bass");
        assert_eq!(found.iter().map(|c| c.beat).collect::<Vec<_>>(), [0.0, 4.0], "{found:?}");
    }

    #[test]
    fn one_chord_for_sixteen_bars_is_told_unless_the_style_holds_it() {
        let played = (0..20).flat_map(|bar| [57.0, 60.0, 64.0].map(|n| note("pad", bar as f64 * 4.0, n, 4.0))).collect();
        let mut song = stage(&[("pad", Role::Other)], played);
        tone(&mut song, 2.0, &|_| 0.2);
        let harmony = |opts: &Opts| score(&song, opts).get("harmony").unwrap().clone();
        let (told, held) = (harmony(&Opts::default()), harmony(&Opts::for_style("drone")));
        assert!(told.fix.contains("20 bars") && told.score + 20.0 < held.score, "{told:?} {held:?}");
    }

    #[test]
    fn a_hook_is_judged_per_phrase_and_a_breathless_stream_never_wins() {
        let hook = |plays: usize| -> Vec<Played> {
            (0..plays).flat_map(|k| {
                [(0.0, 69.0, 1.5), (2.0, 72.0, 0.5), (2.5, 71.0, 0.5), (4.0, 67.0, 2.0), (8.0, 69.0, 1.5), (10.0, 72.0, 0.5), (10.5, 71.0, 0.5), (12.0, 64.0, 2.0)]
                    .map(|(at, n, d)| note("lead", k as f64 * 16.0 + at, n, d))
            }).collect()
        };
        let read = |notes: &[Played]| {
            let line: Vec<&Played> = notes.iter().collect();
            melody(&line, &line, "lead", 4.0)
        };
        let (four, sixteen) = (read(&hook(4)), read(&hook(16)));
        assert_eq!((sixteen.unique, sixteen.phrases, sixteen.within), (1, 16, four.within));
        assert!(sixteen.breath > 0.2 && sixteen.rhythms >= 3, "{} {}", sixteen.breath, sixteen.rhythms);
        let score_of = |notes: Vec<Played>| {
            let mut song = stage(&[("lead", Role::Other)], notes);
            tone(&mut song, 2.0, &|_| 0.2);
            score(&song, &Opts::default()).get("melody").unwrap().score
        };
        let stream = (0..256).map(|i| note("lead", i as f64 * 0.25, [60.0, 64.0, 67.0, 69.0, 72.0, 62.0][i % 6], 0.25)).collect();
        let (hooked, stream) = (score_of(hook(4)), score_of(stream));
        assert!(stream <= 70.0 && hooked > stream + 15.0, "hook {hooked}, stream {stream}");
    }

    #[test]
    fn a_returning_section_name_keeps_its_own_level() {
        let mut song = stage(&[], Vec::new());
        // Quiet a, loud b, loud a, quiet b: the middle boundary has no step.
        tone(&mut song, 8.0, &|t| if (2.0..6.0).contains(&t) { 0.4 } else { 0.05 });
        song.mix.sections = vec![(0.0, "a".into()), (4.0, "b".into()), (8.0, "a".into()), (12.0, "b".into())];
        let got = score(&song, &Opts::default()).get("transitions").unwrap().score;
        assert!((got - 100.0 * 0.5 / 3.0).abs() < 0.1, "{got}");
    }

    #[test]
    fn unchanged_bars_buried_loops_and_a_loud_bass_are_told() {
        let played = (0..24).flat_map(|bar| [note("pad", bar as f64 * 4.0, 60.0, 4.0)]).collect();
        let mut song = stage(&[("pad", Role::Other)], played);
        tone(&mut song, 48.0, &|_| 0.2);
        song.loop_levels = vec![("pad".into(), 0.0), ("shaker".into(), -42.0)];
        let card = score(&song, &Opts::default());
        let still = card.get("evolution").unwrap();
        assert!(still.value.contains("bars 1-24") && still.score < 60.0 && still.fix.contains("at bar 13"), "{still:?}");
        assert!(card.get("parts").unwrap().value.contains("`shaker` sits 42 dB under"), "{card:?}");

        // A bass 10 dB over the kick is not a clean low end.
        let low = |amp: f32| (0..96_000).map(|i| amp * (i as f32 / 48_000.0 * 60.0 * std::f32::consts::TAU).sin()).collect::<Vec<f32>>();
        let stem = |role, amp| crate::render::Stem { role, loops: Vec::new(), left: low(amp), right: low(amp) };
        song.stems = vec![stem(Role::Drums, 0.1), stem(Role::Bass, 0.32)];
        let masking = score(&song, &Opts::default()).get("masking").unwrap().clone();
        assert!(masking.score < 20.0 && masking.fix.contains("dominates"), "{masking:?}");
    }
}
