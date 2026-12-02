#![allow(dead_code)]

/// A music-shaped test signal: chords, a moving bass, hats-like noise bursts
/// and a transient every half second — enough spectral and temporal variety
/// to exercise every class book.
pub fn music(rate: u32, channels: u16, secs: f64) -> Vec<f32> {
    let frames = (rate as f64 * secs) as usize;
    let ch = channels as usize;
    let mut out = vec![0f32; frames * ch];
    let mut noise = 0x853c49e6748fea9bu64;
    let mut rng = move || {
        noise ^= noise >> 12;
        noise ^= noise << 25;
        noise ^= noise >> 27;
        ((noise.wrapping_mul(0x2545F4914F6CDD1D) >> 40) as f32 / 16_777_216.0) * 2.0 - 1.0
    };
    for f in 0..frames {
        let t = f as f64 / rate as f64;
        let bass_hz = 55.0 * (1.0 + ((t * 0.5).floor() % 4.0));
        let bass = (2.0 * std::f64::consts::PI * bass_hz * t).sin() * 0.30;
        let chord = [261.63, 329.63, 392.0, 523.25]
            .iter()
            .map(|&hz| (2.0 * std::f64::consts::PI * hz * t).sin())
            .sum::<f64>()
            * 0.08;
        let shimmer = (2.0 * std::f64::consts::PI * 6000.0 * t).sin()
            * 0.03
            * (2.0 * std::f64::consts::PI * 3.0 * t).sin().max(0.0);
        let hat_gate = if (t * 4.0).fract() < 0.08 { 1.0 } else { 0.0 };
        let kick_phase = (t * 2.0).fract();
        let kick = if kick_phase < 0.05 {
            ((2.0 * std::f64::consts::PI * 60.0 * kick_phase * 20.0).sin()
                * (1.0 - kick_phase / 0.05))
                * 0.5
        } else {
            0.0
        };
        for c in 0..ch {
            let pan = if ch == 1 { 1.0 } else if c == 0 { 0.8 } else { 1.2 };
            let hats = rng() * 0.05 * hat_gate as f32;
            out[f * ch + c] =
                ((bass + chord * pan + shimmer + kick) as f32 + hats).clamp(-1.0, 1.0);
        }
    }
    out
}

pub fn snr_db(reference: &[f32], got: &[f32]) -> f64 {
    assert_eq!(reference.len(), got.len());
    let mut signal = 0f64;
    let mut noise = 0f64;
    for (&r, &g) in reference.iter().zip(got.iter()) {
        signal += r as f64 * r as f64;
        noise += (r as f64 - g as f64) * (r as f64 - g as f64);
    }
    if noise == 0.0 {
        return f64::INFINITY;
    }
    10.0 * (signal / noise).log10()
}

pub fn dense(rate: u32, secs: f64) -> Vec<f32> {
    let frames = (rate as f64 * secs) as usize;
    let mut pcm = Vec::with_capacity(frames * 2);
    let mut states = SEEDS;
    for frame in 0..frames {
        let t = frame as f64 / rate as f64;
        let mut tones = 0.0;
        for hz in [110., 330., 750., 1500., 3000., 5000., 8000., 12000.] {
            tones += 0.04 * (std::f64::consts::TAU * hz * t).sin();
        }
        for state in &mut states {
            let fraction = fraction(state);
            pcm.push(tones as f32 + 0.05 * (2.0 * fraction - 1.0));
        }
    }
    pcm
}

use makepad_audio_decode::vorbis::mdct::window;
use makepad_audio_encode::mdct::MdctFwd;
use std::f64::consts::TAU;

const RATE: usize = 48_000;
const SEEDS: [u64; 2] = [0x853c49e6748fea9b, 0xda3e39cb94b95bdb];
pub const CLICKS: [usize; 4] = [6000, 18000, 30000, 42000];

fn fraction(state: &mut u64) -> f32 {
    *state ^= *state >> 12;
    *state ^= *state << 25;
    *state ^= *state >> 27;
    (state.wrapping_mul(0x2545F4914F6CDD1D) >> 40) as f32 / 16_777_216.0
}

pub fn click_train() -> Vec<f32> {
    let mut pcm = vec![0.; 2 * RATE];
    let mut state = SEEDS[0];
    for f in CLICKS {
        for pair in pcm[2 * f..2 * (f + 48)].chunks_exact_mut(2) {
            pair.fill(fraction(&mut state) - 0.5);
        }
    }
    pcm
}

pub fn noise_bursts() -> Vec<f32> {
    let mut period = [[0.; 2]; 1024];
    let mut states = SEEDS;
    for k in 86..=213 {
        for (c, state) in states.iter_mut().enumerate() {
            let phase = TAU * f64::from(fraction(state));
            for (i, frame) in period.iter_mut().enumerate() {
                frame[c] += 0.0125 * (TAU * (k * i) as f64 / 1024. + phase).sin();
            }
        }
    }
    let mut pcm = Vec::with_capacity(2 * RATE);
    for i in 0..RATE {
        let t = i % 12000;
        let ramp = t.min(4800usize.saturating_sub(t)).min(240) as f64 / 240.;
        pcm.extend(period[i % 1024].map(|x| (ramp * x) as f32));
    }
    pcm
}

pub fn hard_pan() -> Vec<f32> {
    let mut pcm = Vec::with_capacity(2 * RATE);
    let mut state = SEEDS[0];
    for i in 0..RATE {
        let tone = 0.3 * (TAU * 1000. * i as f64 / RATE as f64).sin();
        pcm.extend([tone as f32 + 0.05 * (2. * fraction(&mut state) - 1.), 0.]);
    }
    pcm
}

pub fn centred() -> Vec<f32> {
    let mut pcm = dense(RATE as u32, 1.);
    for frame in pcm.chunks_exact_mut(2) {
        frame[1] = frame[0];
    }
    pcm
}

const BLOCK: usize = 2048;
pub const BANDS: usize = 22;

pub fn band_edges() -> [usize; BANDS + 1] {
    std::array::from_fn(|b| (100. * 2f64.powf(b as f64 / 3.) / 23.4375).round() as usize)
}

pub fn band_energies(pcm: &[f32], channel: usize) -> Vec<[f64; BANDS]> {
    assert!(channel < 2 && pcm.len() % 2 == 0);
    let edges = band_edges();
    let win = window(BLOCK);
    let mut mdct = MdctFwd::new(BLOCK);
    let mut time = [0.; BLOCK];
    let mut spec = [0.; BLOCK / 2];
    pcm.windows(2 * BLOCK).step_by(BLOCK).map(|frame| {
        for i in 0..BLOCK {
            time[i] = frame[2 * i + channel] * win[i];
        }
        mdct.mdct(&time, &mut spec);
        std::array::from_fn(|b| {
            spec[edges[b]..edges[b + 1]].iter().map(|&x| f64::from(x).powi(2)).sum()
        })
    }).collect()
}

pub struct Nmr {
    pub mean: f64,
    pub worst_second: f64,
}

pub fn nmr(reference: &[f32], decoded: &[f32]) -> Nmr {
    let reference = &reference[..decoded.len()];
    let error: Vec<_> = decoded.iter().zip(reference).map(|(d, r)| d - r).collect();
    let edges = band_edges();
    let up = 10f64.powf(-1.5);
    let down = 1e-3;
    let mut frames = Vec::new();
    for channel in 0..2 {
        let signal = band_energies(reference, channel);
        let noise = band_energies(&error, channel);
        frames.resize(signal.len(), (0., 0u32));
        for ((sum, cells), (e, err)) in frames.iter_mut().zip(signal.iter().zip(noise)) {
            let mut spread = *e;
            for b in 1..BANDS {
                spread[b] = spread[b].max(spread[b - 1] * up);
            }
            for b in (0..BANDS - 1).rev() {
                spread[b] = spread[b].max(spread[b + 1] * down);
            }
            for b in 0..BANDS {
                if e[b] > 1e-9 * (edges[b + 1] - edges[b]) as f64 {
                    *sum += (10. * (err[b] / (0.1 * spread[b])).log10()).clamp(-40., 40.);
                    *cells += 1;
                }
            }
        }
    }

    // Keep the timeline for the windows, but give frames without signal no weight.
    let average = |window: &[(f64, u32)]| {
        let mut sum = 0.;
        let mut n = 0;
        for &(db, cells) in window {
            if cells != 0 {
                sum += db / f64::from(cells);
                n += 1;
            }
        }
        (n != 0).then(|| sum / f64::from(n))
    };
    let mean = average(&frames).unwrap_or(f64::NAN);
    let worst_second = if frames.len() < 47 {
        mean
    } else {
        frames.chunks(47).filter(|w| w.len() >= 24).filter_map(average)
            .reduce(f64::max).unwrap_or(f64::NAN)
    };
    Nmr { mean, worst_second }
}

pub fn pre_echo(reference: &[f32], decoded: &[f32]) -> [f64; 4] {
    let energy = |pcm: &[f32]| pcm.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>();
    CLICKS.map(|f| {
        let before = energy(&decoded[2 * (f - 480)..2 * (f - 48)]);
        let click = energy(&reference[2 * f..2 * (f + 240)]);
        (10. * (before / click).log10()).max(-100.)
    })
}

fn band_totals(pcm: &[f32], channel: usize) -> [f64; BANDS] {
    let mut totals = [0.; BANDS];
    for row in band_energies(pcm, channel) {
        for (total, e) in totals.iter_mut().zip(row) {
            *total += e;
        }
    }
    totals
}

pub fn stereo_image(pcm: &[f32]) -> [f64; BANDS] {
    let left = band_totals(pcm, 0);
    let right = band_totals(pcm, 1);
    std::array::from_fn(|b| {
        if left[b] == right[b] { 0. }
        else { (10. * (left[b] / right[b]).log10()).clamp(-120., 120.) }
    })
}

pub fn band_energy_db(reference: &[f32], decoded: &[f32], channel: usize) -> [f64; BANDS] {
    let signal = band_totals(&reference[..decoded.len()], channel);
    let output = band_totals(decoded, channel);
    std::array::from_fn(|b| 10. * (output[b] / signal[b]).log10())
}
