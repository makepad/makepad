//! Bowed-string polish gates: intonation across compass and bow speed, natural release,
//! bow-capture scratch, individual instruments and clamp-order safety for Violin, Viola,
//! Cello, Contrabass. (The body transfer functions are checked next to the model.)

use std::f64::consts::TAU;

use makepad_phys_dsp::Biquad;
use makepad_phys_instruments::bowed::{BowedInstrument, BowedKind};
use makepad_phys_instruments::{midi_to_hz, PhysInstrument};

const KINDS: [BowedKind; 4] = [
    BowedKind::Violin,
    BowedKind::Viola,
    BowedKind::Cello,
    BowedKind::Contrabass,
];

fn fft_in_place(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let ang = -TAU / (len as f64);
        let (wr, wi) = (ang.cos(), ang.sin());
        let mut i = 0usize;
        while i < n {
            let (mut cr, mut ci) = (1.0, 0.0);
            for k in 0..half {
                let vr = re[i + k + half] * cr - im[i + k + half] * ci;
                let vi = re[i + k + half] * ci + im[i + k + half] * cr;
                re[i + k + half] = re[i + k] - vr;
                im[i + k + half] = im[i + k] - vi;
                re[i + k] += vr;
                im[i + k] += vi;
                let nr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = nr;
            }
            i += len;
        }
        len <<= 1;
    }
}

fn rms(x: &[f64]) -> f64 {
    (x.iter().map(|v| v * v).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

fn play_stereo(
    kind: BowedKind,
    fs: f64,
    note: u8,
    vel: u8,
    secs: f64,
    release_at: Option<f64>,
) -> (Vec<f32>, Vec<f32>) {
    let mut inst = BowedInstrument::new(kind, fs as f32);
    render_note(&mut inst, fs, note, vel, secs, release_at)
}

fn render_note(
    inst: &mut BowedInstrument,
    fs: f64,
    note: u8,
    vel: u8,
    secs: f64,
    release_at: Option<f64>,
) -> (Vec<f32>, Vec<f32>) {
    let total = (secs * fs) as usize;
    let mut l = vec![0.0_f32; total];
    let mut r = vec![0.0_f32; total];
    inst.note_on(note, vel);
    let split = release_at.map_or(total, |t| ((t * fs) as usize).min(total));
    inst.render(&mut l[..split], &mut r[..split]);
    if split < total {
        inst.note_off(note);
        inst.render(&mut l[split..], &mut r[split..]);
    }
    (l, r)
}

fn mono(l: &[f32], r: &[f32]) -> Vec<f64> {
    l.iter().zip(r).map(|(&a, &b)| 0.5 * (f64::from(a) + f64::from(b))).collect()
}

fn play(kind: BowedKind, fs: f64, note: u8, vel: u8, secs: f64, release_at: Option<f64>) -> Vec<f64> {
    let (l, r) = play_stereo(kind, fs, note, vel, secs, release_at);
    mono(&l, &r)
}

fn survey_note(kind: BowedKind) -> u8 {
    let (lo, hi) = kind.compass();
    lo + ((hi - lo) as u32 * 2 / 5) as u8
}

/// RMS fraction of the signal above `max(2 kHz, 8 f0)` within `[t0, t1)`.
fn hf_fraction(x: &[f64], fs: f64, f0: f64, t0: f64, t1: f64) -> f64 {
    let fc = (8.0 * f0).max(2000.0);
    let mut hp = Biquad::highpass_butterworth(fs, fc);
    let mut hp2 = Biquad::highpass_butterworth(fs, fc);
    let (a, b) = ((t0 * fs) as usize, (t1 * fs) as usize);
    let hf: Vec<f64> = x.iter().take(b).map(|&s| hp2.process(hp.process(s))).skip(a).collect();
    rms(&hf) / rms(&x[a..b]).max(1e-12)
}

/// Fundamental frequency (Hz) of `x`: Hann-windowed spectral peak near `target`, interpolated.
fn peak_hz(x: &[f64], fs: f64, target: f64) -> f64 {
    let n = 65_536usize;
    let mut re = vec![0.0; n];
    let mut im = vec![0.0; n];
    let len = x.len().min(n);
    for (i, &v) in x.iter().take(n).enumerate() {
        re[i] = v * (0.5 - 0.5 * (TAU * i as f64 / (len - 1) as f64).cos());
    }
    fft_in_place(&mut re, &mut im);
    let power = |k: usize| re[k] * re[k] + im[k] * im[k];
    let df = fs / n as f64;
    let (k0, k1) = ((0.92 * target / df) as usize, (1.08 * target / df) as usize + 1);
    let best = (k0..=k1).fold(k0, |b, k| if power(k) > power(b) { k } else { b });
    let m = |k: usize| power(k).sqrt().max(1e-20).ln();
    let d = m(best - 1) - 2.0 * m(best) + m(best + 1);
    let delta = if d.abs() > 1e-12 { (0.5 * (m(best - 1) - m(best + 1)) / d).clamp(-0.5, 0.5) } else { 0.0 };
    (best as f64 + delta) * df
}

fn cents(measured: f64, target: f64) -> f64 {
    1200.0 * (measured / target).log2()
}

/// Run `check` for every kind on its own thread and surface the first failure.
fn for_each_kind(check: fn(BowedKind)) {
    let handles: Vec<_> = KINDS.iter().map(|&k| std::thread::spawn(move || check(k))).collect();
    for h in handles {
        h.join().expect("bowed physics check failed");
    }
}

#[test]
fn intonation_holds_across_compass_and_bow_speed() {
    for_each_kind(|kind| {
        let fs = 48_000.0;
        let (lo, hi) = kind.compass();
        for note in (lo..=hi).step_by(2).chain([hi]) {
            let target = midi_to_hz(note);
            for vel in [50u8, 90, 120] {
                let x = play(kind, fs, note, vel, 0.75, None);
                let err = cents(peak_hz(&x[(0.12 * fs) as usize..], fs, target), target);
                assert!(
                    err.abs() <= 2.0,
                    "{} note {} v{}: {:+.2} cents",
                    kind.name(),
                    note,
                    vel,
                    err
                );
            }
        }
    });
}

#[test]
fn released_note_rings_down_instead_of_being_gated() {
    for_each_kind(|kind| {
        let fs = 48_000.0;
        let note = survey_note(kind);
        let y = play(kind, fs, note, 90, 2.5, Some(1.0));
        let level = |t0: f64, t1: f64| 20.0 * rms(&y[(t0 * fs) as usize..(t1 * fs) as usize]).log10();
        let (steady, d50, d200, d400, d800) =
            (level(0.9, 1.0), level(1.05, 1.07), level(1.20, 1.22), level(1.40, 1.42), level(1.80, 1.82));
        let name = kind.name();
        assert!(d50 > steady - 8.0, "{name}: gated at release ({d50:.1} vs {steady:.1} dB)");
        assert!(d200 > steady - 30.0, "{name}: no ring after 200 ms ({d200:.1} vs {steady:.1} dB)");
        assert!(d200 > d400 + 3.0 && d400 > d800 + 6.0, "{name}: decay not smooth {d200:.1} {d400:.1} {d800:.1}");
        assert!(d800 < steady - 40.0, "{name}: rings for too long ({d800:.1} vs {steady:.1} dB)");
    });
}

#[test]
fn bow_capture_scratch_grows_with_bow_speed_and_settles() {
    for_each_kind(|kind| {
        let fs = 48_000.0;
        let note = survey_note(kind);
        let f0 = midi_to_hz(note);
        let name = kind.name();
        let mut prev_onset_hf = 0.0;
        for vel in [60u8, 90, 120] {
            let y = play(kind, fs, note, vel, 0.9, None);
            let steady = rms(&y[(0.5 * fs) as usize..(0.85 * fs) as usize]);
            let onset_rms = rms(&y[(0.005 * fs) as usize..(0.060 * fs) as usize]);
            let onset_share = hf_fraction(&y, fs, f0, 0.005, 0.060);
            let steady_share = hf_fraction(&y, fs, f0, 0.5, 0.85);
            let settled_share = hf_fraction(&y, fs, f0, 0.30, 0.45);
            // The attack is noisier than the sustained tone and the noise share settles.
            assert!(
                onset_share > 1.5 * steady_share,
                "{name} v{vel}: no scratch transient (onset {onset_share:.3}, steady {steady_share:.3})"
            );
            assert!(
                (settled_share / steady_share - 1.0).abs() < 0.5,
                "{name} v{vel}: capture not settled by 300 ms ({settled_share:.3} vs {steady_share:.3})"
            );
            // Scratch loudness (relative to the sustained tone) rises with bow speed.
            let onset_hf = onset_share * onset_rms / steady;
            assert!(onset_hf > prev_onset_hf, "{name} v{vel}: scratch {onset_hf:.4} not above {prev_onset_hf:.4}");
            prev_onset_hf = onset_hf;
        }
    });
}

#[test]
fn bow_capture_starts_the_tone_promptly_and_holds_it_steady() {
    for_each_kind(|kind| {
        let fs = 48_000.0;
        let (lo, hi) = kind.compass();
        let win = (0.010 * fs) as usize;
        for note in lo..=hi {
            let x = play(kind, fs, note, 90, 0.9, None);
            let steady = rms(&x[(0.5 * fs) as usize..(0.75 * fs) as usize]);
            let onset = (0..(0.3 * fs) as usize)
                .step_by(24)
                .find(|&p| rms(&x[p..p + win]) >= 0.5 * steady)
                .map_or(f64::INFINITY, |p| (p + win / 2) as f64 / fs);
            assert!(onset < 0.110, "{} note {}: tone starts after {:.0} ms", kind.name(), note, onset * 1e3);
            let w = ((2.5 / midi_to_hz(note)).max(0.010) * fs) as usize;
            for p in ((0.30 * fs) as usize..(0.75 * fs) as usize).step_by(480) {
                let r = rms(&x[p..p + w]);
                assert!(
                    (r / steady - 1.0).abs() < 0.3,
                    "{} note {}: level wanders at {:.0} ms ({:.3} vs {:.3})",
                    kind.name(),
                    note,
                    p as f64 * 1e3 / fs,
                    r,
                    steady
                );
            }
        }
    });
}

#[test]
fn individual_instruments_differ_but_stay_in_tune() {
    for_each_kind(|kind| {
        let fs = 48_000.0;
        let note = survey_note(kind);
        let target = midi_to_hz(note);
        let take = |variation: u64| {
            let mut inst = BowedInstrument::with_variation(kind, fs as f32, variation);
            let (l, r) = render_note(&mut inst, fs, note, 90, 0.75, None);
            mono(&l, &r)
        };
        let (a, b) = (take(0), take(7));
        let diff = a.iter().zip(&b).map(|(p, q)| (p - q) * (p - q)).sum::<f64>().sqrt();
        let norm = a.iter().map(|p| p * p).sum::<f64>().sqrt();
        assert!(diff > 0.2 * norm, "{}: variation seeds sound identical", kind.name());
        for x in [&a, &b] {
            let err = cents(peak_hz(&x[(0.12 * fs) as usize..], fs, target), target);
            assert!(err.abs() <= 2.0, "{}: variation out of tune {:+.2} cents", kind.name(), err);
        }
    });
}

#[test]
fn extreme_sample_rates_and_registers_stay_finite_and_bounded() {
    for_each_kind(|kind| {
        let (lo, hi) = kind.compass();
        for fs in [8_000.0, 11_025.0, 22_050.0, 192_000.0] {
            for note in [lo, (lo + hi) / 2, hi] {
                let (l, r) = play_stereo(kind, fs, note, 120, 0.25, None);
                let peak = l.iter().chain(&r).fold(0.0_f32, |m, &v| m.max(v.abs()));
                assert!(
                    l.iter().chain(&r).all(|v| v.is_finite()) && peak <= 1.0,
                    "{} note {} at {} Hz: peak {}",
                    kind.name(),
                    note,
                    fs,
                    peak
                );
            }
        }
    });
}

// ───────────────────────────── v3 measurements ─────────────────────────────

/// Fundamental (Hz) around `t` seconds: normalized autocorrelation over `[lo_hz, hi_hz]`
/// on a window of two periods of the lowest candidate, first strong peak, parabolic refinement.
fn v3_inst_freq(x: &[f64], fs: f64, t: f64, lo_hz: f64, hi_hz: f64) -> f64 {
    let lag_min = (fs / hi_hz).floor() as usize;
    let lag_max = (fs / lo_hz).ceil() as usize;
    let win = (1.5 * lag_max as f64) as usize;
    let start = ((t * fs) as usize).saturating_sub(win / 2);
    if start + win + lag_max + 2 >= x.len() {
        return f64::NAN;
    }
    let ac = |lag: usize| -> f64 {
        let (mut xy, mut xx, mut yy) = (0.0, 0.0, 0.0);
        for i in start..start + win {
            xy += x[i] * x[i + lag];
            xx += x[i] * x[i];
            yy += x[i + lag] * x[i + lag];
        }
        xy / (xx * yy).sqrt().max(1e-20)
    };
    let vals: Vec<f64> = (lag_min..=lag_max + 1).map(ac).collect();
    let best = vals.iter().cloned().fold(f64::MIN, f64::max);
    let mut k = 1;
    while k + 2 < vals.len() {
        if vals[k] >= 0.85 * best && vals[k] >= vals[k - 1] && vals[k] >= vals[k + 1] {
            break;
        }
        k += 1;
    }
    let (a, b, c) = (vals[k - 1], vals[k], vals[k + 1]);
    let d = a - 2.0 * b + c;
    let delta = if d.abs() > 1e-12 { (0.5 * (a - c) / d).clamp(-0.5, 0.5) } else { 0.0 };
    fs / ((lag_min + k) as f64 + delta)
}

/// `from` for about a second, a `gap_s` gap, then `to` slurred in and held for `hold_s` (legato as
/// the audition lines play it). Returns the mono signal and the sample of the second note_on.
fn v3_interval(kind: BowedKind, variation: u64, fs: f64, from: u8, to: u8, vel: u8, gap_s: f64, hold_s: f64) -> (Vec<f64>, usize) {
    let mut inst = BowedInstrument::with_variation(kind, fs as f32, variation);
    let seg = |inst: &mut BowedInstrument, secs: f64| {
        let n = (secs * fs) as usize;
        let (mut l, mut r) = (vec![0.0_f32; n], vec![0.0_f32; n]);
        inst.render(&mut l, &mut r);
        mono(&l, &r)
    };
    inst.note_on(from, vel);
    let mut x = seg(&mut inst, 1.0);
    inst.note_off(from);
    x.extend(seg(&mut inst, gap_s));
    let on = x.len();
    inst.note_on(to, vel);
    x.extend(seg(&mut inst, hold_s));
    (x, on)
}

/// Harmonic `k` level (dB) of a signal around `t`: peak of a 50 ms Hann DFT within 1.5 % of `k f0`.
fn v3_harm_db(x: &[f64], fs: f64, t: f64, f0: f64, k: usize, win_s: f64) -> f64 {
    let n = (win_s * fs) as usize;
    let s = ((t * fs) as usize).saturating_sub(n / 2);
    if s + n > x.len() {
        return f64::NAN;
    }
    let mut best = 0.0_f64;
    let f_c = k as f64 * f0;
    for step in -6..=6 {
        let f = f_c * (1.0 + 0.0025 * f64::from(step));
        let (mut re, mut im) = (0.0, 0.0);
        for i in 0..n {
            let w = 0.5 - 0.5 * (TAU * i as f64 / (n - 1) as f64).cos();
            let ph = TAU * f * i as f64 / fs;
            re += x[s + i] * w * ph.cos();
            im -= x[s + i] * w * ph.sin();
        }
        best = best.max((re * re + im * im).sqrt());
    }
    20.0 * (best / n as f64).max(1e-12).log10()
}

fn v3_std(v: &[f64]) -> f64 {
    let m = v.iter().sum::<f64>() / v.len() as f64;
    (v.iter().map(|a| (a - m) * (a - m)).sum::<f64>() / v.len() as f64).sqrt()
}

fn v3_median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// Std (dB) over 50 ms frames of `[t0, t1)`, per harmonic in `ks`.
fn v3_harmonic_motions(x: &[f64], fs: f64, f0: f64, ks: std::ops::RangeInclusive<usize>, t0: f64, t1: f64) -> Vec<f64> {
    let times: Vec<f64> = (0..).map(|i| t0 + 0.05 * f64::from(i)).take_while(|&t| t < t1).collect();
    ks.map(|k| {
        let lv: Vec<f64> = times.iter().map(|&t| v3_harm_db(x, fs, t, f0, k, 0.05)).collect();
        v3_std(&lv)
    })
    .collect()
}

/// Waveform change from one cycle to the next (dB below the signal) over 50 ms frames of
/// `[t0, t1)`: median over frames of the best-lag residual `x(t) - x(t + P)`.
fn v3_cycle_residual_db(x: &[f64], fs: f64, f0: f64, t0: f64, t1: f64) -> f64 {
    let n = (0.05 * fs) as usize;
    let p0 = fs / f0;
    let at = |t: f64| -> f64 {
        let i = t.floor() as usize;
        let fr = t - i as f64;
        x[i] * (1.0 - fr) + x[i + 1] * fr
    };
    let mut vals = Vec::new();
    let mut t = t0;
    while t + 0.05 < t1 {
        let s = (t * fs) as usize;
        let sig: f64 = (0..n).map(|i| x[s + i] * x[s + i]).sum();
        let mut best = f64::MAX;
        for step in -40..=40 {
            let p = p0 * (1.0 + 0.0004 * f64::from(step));
            let res: f64 = (0..n).map(|i| { let d = x[s + i] - at((s + i) as f64 + p); d * d }).sum();
            best = best.min(res);
        }
        vals.push(10.0 * (best / sig.max(1e-20)).max(1e-12).log10());
        t += 0.05;
    }
    v3_median(vals)
}

/// Median over harmonics `ks` of the vibrato-rate amplitude modulation: half the 10-90 % spread (dB)
/// of the harmonic level over 25 ms frames.
fn v3_vibrato_am_db(x: &[f64], fs: f64, f0: f64, ks: std::ops::RangeInclusive<usize>, t0: f64, t1: f64) -> f64 {
    let times: Vec<f64> = (0..).map(|i| t0 + 0.0125 * f64::from(i)).take_while(|&t| t < t1).collect();
    v3_median(
        ks.map(|k| {
            let mut lv: Vec<f64> = times.iter().map(|&t| v3_harm_db(x, fs, t, f0, k, 0.04)).collect();
            lv.sort_by(|a, b| a.partial_cmp(b).unwrap());
            0.5 * (lv[lv.len() * 9 / 10] - lv[lv.len() / 10])
        })
        .collect(),
    )
}

#[test]
fn v3_bowed_interval_change_settles_without_a_glide() {
    let fs = 48_000.0;
    for (kind, from, to) in [
        (BowedKind::Violin, 67u8, 74u8),
        (BowedKind::Violin, 74, 83),
        (BowedKind::Viola, 60, 67),
        (BowedKind::Cello, 36, 43),
        (BowedKind::Cello, 55, 60),
    ] {
        let (x, on) = v3_interval(kind, 3, fs, from, to, 82, 0.020, 0.40);
        let (f_old, f_new) = (midi_to_hz(from), midi_to_hz(to));
        let at = |ms: f64| {
            let f = v3_inst_freq(&x, fs, on as f64 / fs + ms / 1e3, 0.8 * f_old.min(f_new), 1.25 * f_old.max(f_new));
            cents(f, f_new)
        };
        let name = format!("{} {from}->{to}", kind.name());
        // The finger stops the new length at once: no portamento from the old pitch.
        assert!(at(30.0).abs() < 35.0, "{name}: {:+.0} cents off 30 ms after the new note", at(30.0));
        for ms in [40.0, 60.0, 100.0] {
            assert!(at(ms).abs() < 15.0, "{name}: {:+.0} cents off {ms} ms after the new note", at(ms));
        }
        // The change is a bow change, not a click: no step larger than the tone itself makes.
        let step = |a: usize, b: usize| (a..b).map(|i| (x[i + 1] - x[i]).abs()).fold(0.0, f64::max);
        let (before, across) = (step(on - 24_000, on - 1_000), step(on - 200, on + 4_800));
        assert!(across < 1.6 * before, "{name}: click at the change ({across:.4} vs {before:.4})");
    }
}

#[test]
fn v3_bowed_sustain_harmonics_keep_moving() {
    for_each_kind(|kind| {
        let fs = 48_000.0;
        let note = survey_note(kind);
        let f0 = midi_to_hz(note);
        let x = play(kind, fs, note, 80, 3.2, None);
        let name = kind.name();
        let motions = v3_harmonic_motions(&x, fs, f0, 3..=10, 0.6, 3.0);
        let motion = motions.iter().sum::<f64>() / motions.len() as f64;
        assert!((0.95..4.0).contains(&motion), "{name}: upper harmonics move {motion:.2} dB");
        // Life is tonal: the noise above the harmonics stays well below the tone.
        let share = hf_fraction(&x, fs, f0, 0.8, 2.5);
        assert!(share < 0.08, "{name}: sustained noise share {share:.3}");
        // Cycle-to-cycle waveform repeats to better than 30 dB, not like a looped oscillator.
        let cyc = v3_cycle_residual_db(&x, fs, f0, 0.6, 3.0);
        assert!((-45.0..-26.0).contains(&cyc), "{name}: cycle residual {cyc:.1} dB");
    });
}

#[test]
fn v3_bowed_vibrato_sweeps_the_harmonics_across_the_body() {
    for_each_kind(|kind| {
        let fs = 48_000.0;
        let note = survey_note(kind);
        let mut inst = BowedInstrument::new(kind, fs as f32);
        inst.control(makepad_phys_instruments::PhysControl::Modulation, 0.5);
        let (l, r) = render_note(&mut inst, fs, note, 80, 3.0, None);
        let am = v3_vibrato_am_db(&mono(&l, &r), fs, midi_to_hz(note), 3..=12, 1.0, 2.9);
        assert!(am > 2.5, "{}: vibrato amplitude modulation only {am:.2} dB", kind.name());
    });
}

#[test]
fn v3_bowed_strokes_alternate_and_differ() {
    for_each_kind(|kind| {
        let fs = 48_000.0;
        let note = survey_note(kind);
        let note_hz = midi_to_hz(note);
        let mut inst = BowedInstrument::with_variation(kind, fs as f32, 4);
        let stroke = |inst: &mut BowedInstrument| {
            let (l, r) = render_note(inst, fs, note, 80, 1.2, Some(1.0));
            let x = mono(&l, &r);
            // Rest between strokes so each is a fresh stroke, not a slur.
            let mut sl = vec![0.0_f32; fs as usize];
            let mut sr = vec![0.0_f32; fs as usize];
            inst.render(&mut sl, &mut sr);
            x
        };
        let strokes: Vec<Vec<f64>> = (0..4).map(|_| stroke(&mut inst)).collect();
        // Down-bow and up-bow drive the bridge with opposite sign: a cycle of the sustained tone
        // folded to 64 phase bins matches the next stroke's only when it is inverted.
        let cycle = |x: &[f64]| -> Vec<f64> {
            let seg = &x[(0.4 * fs) as usize..(0.9 * fs) as usize];
            let p = fs / peak_hz(seg, fs, note_hz);
            let (mut sum, mut cnt) = (vec![0.0_f64; 64], vec![0.0_f64; 64]);
            for (i, &v) in seg.iter().enumerate() {
                let bin = (((i as f64 / p).fract()) * 64.0) as usize;
                sum[bin.min(63)] += v;
                cnt[bin.min(63)] += 1.0;
            }
            let c: Vec<f64> = sum.iter().zip(&cnt).map(|(s, n)| s / n.max(1.0)).collect();
            let m = c.iter().sum::<f64>() / 64.0;
            c.iter().map(|v| v - m).collect()
        };
        let best = |a: &[f64], b: &[f64], sign: f64| -> f64 {
            let (aa, bb) = (a.iter().map(|v| v * v).sum::<f64>(), b.iter().map(|v| v * v).sum::<f64>());
            (0..64)
                .map(|s| (0..64).map(|i| a[i] * sign * b[(i + s) % 64]).sum::<f64>() / (aa * bb).sqrt())
                .fold(f64::MIN, f64::max)
        };
        let cycles: Vec<Vec<f64>> = strokes.iter().map(|x| cycle(x)).collect();
        for w in cycles.windows(2) {
            let (same, inverted) = (best(&w[0], &w[1], 1.0), best(&w[0], &w[1], -1.0));
            assert!(inverted > same + 0.1, "{}: bow direction does not alternate (same {same:.2}, inverted {inverted:.2})", kind.name());
        }
        // Strokes are not clones.
        for w in strokes.windows(2) {
            let (a, b) = (&w[0][(0.3 * fs) as usize..(0.9 * fs) as usize], &w[1][(0.3 * fs) as usize..(0.9 * fs) as usize]);
            let diff = a.iter().zip(b).map(|(p, q)| (p.abs() - q.abs()).powi(2)).sum::<f64>().sqrt();
            let norm = a.iter().map(|p| p * p).sum::<f64>().sqrt();
            assert!(diff > 0.1 * norm, "{}: consecutive strokes are clones", kind.name());
        }
    });
}

#[test]
fn v3_bowed_individual_instruments_move_independently() {
    for_each_kind(|kind| {
        let fs = 48_000.0;
        let note = survey_note(kind);
        let f0 = midi_to_hz(note);
        const FRAMES: usize = 96;
        let trace = |variation: u64| -> Vec<Vec<f64>> {
            let mut inst = BowedInstrument::with_variation(kind, fs as f32, variation);
            let (l, r) = render_note(&mut inst, fs, note, 80, 5.6, None);
            let x = mono(&l, &r);
            (3..=10)
                .map(|k| (0..FRAMES).map(|i| v3_harm_db(&x, fs, 0.6 + 0.05 * i as f64, f0, k, 0.05)).collect())
                .collect()
        };
        // Deviations of each harmonic from its own mean must not follow the other instrument's.
        let mut corr = Vec::new();
        for (va, vb) in [(1u64, 2u64), (3, 4)] {
            let (a, b) = (trace(va), trace(vb));
            for (ta, tb) in a.iter().zip(&b) {
                let (ma, mb) = (ta.iter().sum::<f64>() / FRAMES as f64, tb.iter().sum::<f64>() / FRAMES as f64);
                let (mut ab, mut aa, mut bb) = (0.0, 0.0, 0.0);
                for (p, q) in ta.iter().zip(tb) {
                    ab += (p - ma) * (q - mb);
                    aa += (p - ma) * (p - ma);
                    bb += (q - mb) * (q - mb);
                }
                corr.push(ab / (aa * bb).sqrt().max(1e-12));
            }
        }
        let mean_abs = corr.iter().map(|c| c.abs()).sum::<f64>() / corr.len() as f64;
        assert!(mean_abs < 0.45, "{}: two instruments move in lockstep (|corr| {mean_abs:.2}: {corr:?})", kind.name());
    });
}

#[test]
fn v3_bowed_intonation_keeps_margin_for_every_individual() {
    for_each_kind(|kind| {
        let fs = 48_000.0;
        let (lo, hi) = kind.compass();
        for var in [0u64, 5, 9] {
            for note in (lo..=hi).step_by(3).chain([hi]) {
                let target = midi_to_hz(note);
                for vel in [50u8, 90, 120] {
                    let mut inst = BowedInstrument::with_variation(kind, fs as f32, var);
                    let (l, r) = render_note(&mut inst, fs, note, vel, 0.75, None);
                    let x = mono(&l, &r);
                    let err = cents(peak_hz(&x[(0.12 * fs) as usize..], fs, target), target);
                    assert!(err.abs() <= 1.6, "{} var {var} note {note} v{vel}: {err:+.2} cents", kind.name());
                }
            }
        }
    });
}

#[test]
fn v3b_contrabass_bow_changes_catch_the_low_strings_like_a_fresh_stroke() {
    // A bow change on a slow, still-swinging bass string must lock into the same steady motion
    // as a fresh stroke: no raucous multiple slipping that rattles from cycle to cycle, and no
    // intonation loop dragged off pitch by irregular slips. Legato as the audition bass plays it.
    let fs = 48_000.0;
    let kind = BowedKind::Contrabass;
    let jobs: Vec<_> = [60u8, 86, 120]
        .into_iter()
        .map(|vel| {
            std::thread::spawn(move || {
                let (mut rattle, mut wobble) = (Vec::new(), Vec::new());
                for note in (28u8..=43).step_by(3) {
                    let f0 = midi_to_hz(note);
                    // Cycle residual (dB) and pitch (cents: mean, std) over the settled tone.
                    let measure = |x: &[f64], t0: f64| {
                        let cyc = v3_cycle_residual_db(x, fs, f0, t0 + 0.35, t0 + 0.95);
                        let pitch: Vec<f64> = (0..30)
                            .map(|i| cents(v3_inst_freq(x, fs, t0 + 0.35 + 0.02 * f64::from(i), 0.8 * f0, 1.25 * f0), f0))
                            .collect();
                        (cyc, pitch.iter().sum::<f64>() / 30.0, v3_std(&pitch))
                    };
                    let mut inst = BowedInstrument::with_variation(kind, fs as f32, 11);
                    let (l, r) = render_note(&mut inst, fs, note, vel, 1.0, None);
                    let (fresh, _, _) = measure(&mono(&l, &r), 0.0);
                    for from in [note + 5, note - 3] {
                        if from < kind.compass().0 {
                            continue;
                        }
                        let (x, on) = v3_interval(kind, 11, fs, from, note, vel, 0.041, 1.0);
                        let (cyc, mean, std) = measure(&x, on as f64 / fs);
                        assert!(mean.abs() < 3.0 && std < 2.0, "v{vel} {from}->{note}: pitch {mean:+.1} cents, wobble {std:.2} cents");
                        rattle.push(cyc - fresh);
                        wobble.push(std);
                    }
                }
                let (rattle, wobble) = (v3_median(rattle), v3_median(wobble));
                assert!(rattle < 3.0, "v{vel}: bow changes rattle {rattle:+.1} dB more than fresh strokes");
                assert!(wobble < 0.6, "v{vel}: bow changes wobble {wobble:.2} cents");
            })
        })
        .collect();
    for job in jobs {
        job.join().expect("contrabass bow-change check failed");
    }
}
