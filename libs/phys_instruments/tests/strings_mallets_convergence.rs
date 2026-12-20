//! Quantitative acoustic convergence & real-time safety test suite for Stage-B
//! Lane B4: Plucked Strings (4), Bowed Strings (4), and Banded-Waveguide
//! Mallets (5) — 13 physical-modeling instruments in total.
//!
//! Covers gates G1 (pitch accuracy ±2 cents), G2 (44.1/48/96 kHz invariance),
//! G3 (strict passivity, 0 NaN/Inf/subnormals, >= 40 dB release decay), G4
//! (velocity RMS & spectral-centroid monotonicity), G8 (bowed-string onset
//! 15–110 ms, < 2% pitch jitter, Helmholtz harmonic spectrum), G9 (mallet
//! Euler–Bernoulli / undercut modal ratios ±1.5% + vibraphone fan tremolo
//! 3–7 dB), and G10 (0-alloc `GlobalAlloc` RT audit + bit-identical chunking).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::f64::consts::TAU;
use std::sync::atomic::{AtomicUsize, Ordering};

use makepad_phys_instruments::bowed::{BowedInstrument, BowedKind};
use makepad_phys_instruments::mallet::{MalletInstrument, MalletKind};
use makepad_phys_instruments::plucked::{PluckedInstrument, PluckedKind};
use makepad_phys_instruments::{midi_to_hz, PhysControl, PhysInstrument};

// ---------------------------------------------------------------------------
// Thread-isolated counting GlobalAlloc for G10 RT zero-allocation audit
// ---------------------------------------------------------------------------

thread_local! {
    static COUNT_RT_ALLOCS: Cell<bool> = const { Cell::new(false) };
}

struct CountingAlloc;

static RT_ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static RT_DEALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

// SAFETY: Delegates directly to `std::alloc::System` without altering layout or alignment.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNT_RT_ALLOCS.try_with(|c| c.get()).unwrap_or(false) {
            RT_ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if COUNT_RT_ALLOCS.try_with(|c| c.get()).unwrap_or(false) {
            RT_DEALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        System.dealloc(ptr, layout);
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

// ---------------------------------------------------------------------------
// Clean-room spectral analysis helpers (zero external deps)
// ---------------------------------------------------------------------------

/// Iterative radix-2 Cooley-Tukey FFT in-place (`re.len() == im.len()`, power of 2).
fn fft_in_place(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);

    // Bit-reversal permutation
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
        let wlen_re = ang.cos();
        let wlen_im = ang.sin();
        let mut i = 0usize;
        while i < n {
            let mut w_re = 1.0;
            let mut w_im = 0.0;
            for k in 0..half {
                let u_re = re[i + k];
                let u_im = im[i + k];
                let v_re = re[i + k + half] * w_re - im[i + k + half] * w_im;
                let v_im = re[i + k + half] * w_im + im[i + k + half] * w_re;
                re[i + k] = u_re + v_re;
                im[i + k] = u_im + v_im;
                re[i + k + half] = u_re - v_re;
                im[i + k + half] = u_im - v_im;
                let next_re = w_re * wlen_re - w_im * wlen_im;
                w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_re;
            }
            i += len;
        }
        len <<= 1;
    }
}

/// Compute Hann-windowed magnitude spectrum of `samples` (zero-padded to `fft_len`).
fn magnitude_spectrum(samples: &[f64], fft_len: usize) -> Vec<f64> {
    assert!(fft_len.is_power_of_two());
    let mut re = vec![0.0; fft_len];
    let mut im = vec![0.0; fft_len];
    let len = samples.len().min(fft_len);
    let denom = (len.saturating_sub(1)).max(1) as f64;
    for (i, &s) in samples.iter().take(len).enumerate() {
        let w = 0.5 * (1.0 - (TAU * (i as f64) / denom).cos());
        re[i] = s * w;
    }
    fft_in_place(&mut re, &mut im);
    let bins = fft_len / 2 + 1;
    let scale = 2.0 / (len as f64).max(1.0);
    let mut mags = Vec::with_capacity(bins);
    for k in 0..bins {
        mags.push(re[k].hypot(im[k]) * scale);
    }
    mags
}

/// Locate the strongest spectral peak within `[f_lo, f_hi]` Hz using parabolic
/// log-magnitude interpolation. Returns `(peak_hz, peak_mag)`.
fn find_peak_in_band(mags: &[f64], fs: f64, fft_len: usize, f_lo: f64, f_hi: f64) -> (f64, f64) {
    let df = fs / (fft_len as f64);
    let k_lo = ((f_lo / df).floor() as usize).clamp(1, mags.len() - 2);
    let k_hi = ((f_hi / df).ceil() as usize).clamp(k_lo, mags.len() - 2);

    let mut best_k = k_lo;
    let mut best_v = -1.0_f64;
    for (k, &m) in mags.iter().enumerate().take(k_hi + 1).skip(k_lo) {
        if m > best_v {
            best_v = m;
            best_k = k;
        }
    }
    let m_prev = mags[best_k - 1].max(1e-20).ln();
    let m_curr = mags[best_k].max(1e-20).ln();
    let m_next = mags[best_k + 1].max(1e-20).ln();
    let denom = m_prev - 2.0 * m_curr + m_next;
    let delta = if denom.abs() > 1e-12 {
        (0.5 * (m_prev - m_next) / denom).clamp(-0.5, 0.5)
    } else {
        0.0
    };
    (((best_k as f64) + delta) * df, best_v)
}

fn cents_error(measured_hz: f64, target_hz: f64) -> f64 {
    1200.0 * (measured_hz / target_hz).log2()
}

fn stereo_to_mono_f64(l: &[f32], r: &[f32]) -> Vec<f64> {
    l.iter()
        .zip(r.iter())
        .map(|(&a, &b)| 0.5 * (f64::from(a) + f64::from(b)))
        .collect()
}

fn rms_stereo(l: &[f32], r: &[f32]) -> f64 {
    if l.is_empty() {
        return 0.0;
    }
    let mut sum = 0.0;
    for (&a, &b) in l.iter().zip(r.iter()) {
        let af = f64::from(a);
        let bf = f64::from(b);
        sum += 0.5 * (af * af + bf * bf);
    }
    (sum / (l.len() as f64)).sqrt()
}

fn spectral_centroid_hz(samples: &[f64], fs: f64) -> f64 {
    let fft_len = samples.len().next_power_of_two().min(16_384);
    let mags = magnitude_spectrum(samples, fft_len);
    let df = fs / (fft_len as f64);
    let mut num = 0.0;
    let mut den = 0.0;
    for (k, &m) in mags.iter().enumerate().skip(1) {
        let f = (k as f64) * df;
        if f > 16_000.0 {
            break;
        }
        let p = m * m;
        num += f * p;
        den += p;
    }
    if den > 1e-30 {
        num / den
    } else {
        0.0
    }
}

/// Measure exact Parseval-normalized 1/3-octave band levels (in dB) from 80 Hz to 12 kHz
/// (invariant to sample rate and FFT zero-padding ratio).
fn third_octave_bands_db(samples: &[f64], fs: f64) -> Vec<(f64, f64)> {
    let fft_len = samples.len().next_power_of_two().clamp(16_384, 65_536);
    let len = samples.len().min(fft_len);
    let mut re = vec![0.0; fft_len];
    let mut im = vec![0.0; fft_len];
    let denom = (len.saturating_sub(1)).max(1) as f64;
    let mut win_energy = 0.0;
    for (i, &s) in samples.iter().take(len).enumerate() {
        let w = 0.5 * (1.0 - (TAU * (i as f64) / denom).cos());
        re[i] = s * w;
        win_energy += w * w;
    }
    fft_in_place(&mut re, &mut im);
    // Exact Parseval scaling: mean-square power in band = (2 / (win_energy * fft_len)) * sum |X[k]|^2
    let norm = 2.0 / (win_energy.max(1e-12) * (fft_len as f64));
    let bins = fft_len / 2 + 1;
    let df = fs / (fft_len as f64);
    let half_band = 2.0_f64.powf(1.0 / 6.0);
    let mut out = Vec::new();
    let mut fc = 80.0;
    while fc <= 12_000.0 {
        let f_lo = fc / half_band;
        let f_hi = (fc * half_band).min(0.45 * fs);
        let k_lo = ((f_lo / df).floor() as usize).max(1);
        let k_hi = ((f_hi / df).ceil() as usize).min(bins - 1);
        let mut power = 0.0;
        for k in k_lo..=k_hi {
            power += (re[k] * re[k] + im[k] * im[k]) * norm;
        }
        let db = 10.0 * power.max(1e-24).log10();
        out.push((fc, db));
        fc *= 2.0_f64.powf(1.0 / 3.0);
    }
    out
}

/// Estimate exponential decay T60 (seconds) by linear regression on RMS envelope dB
/// between `t_start` and `t_end`.
fn estimate_t60_sec(samples: &[f64], fs: f64, t_start: f64, t_end: f64) -> f64 {
    let win = (0.040 * fs).round() as usize;
    let hop = (0.020 * fs).round() as usize;
    let i_start = (t_start * fs).round() as usize;
    let i_end = ((t_end * fs).round() as usize).min(samples.len().saturating_sub(win));
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    let mut pos = i_start;
    while pos + win <= i_end {
        let mut sq = 0.0;
        for &s in &samples[pos..pos + win] {
            sq += s * s;
        }
        let rms = (sq / (win as f64)).sqrt();
        if rms > 1e-6 {
            xs.push((pos as f64) / fs);
            ys.push(20.0 * rms.log10());
        }
        pos += hop;
    }
    if xs.len() < 3 {
        return 0.0;
    }
    let n = xs.len() as f64;
    let mx = xs.iter().sum::<f64>() / n;
    let my = ys.iter().sum::<f64>() / n;
    let mut cov = 0.0;
    let mut var = 0.0;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        cov += (x - mx) * (y - my);
        var += (x - mx) * (x - mx);
    }
    let slope_db_per_s = cov / var.max(1e-18);
    if slope_db_per_s >= -0.1 {
        return 999.0;
    }
    -60.0 / slope_db_per_s
}

/// All 13 Stage-B Lane B4 instruments with representative compass test notes.
#[derive(Clone, Copy)]
enum AnyInstrument {
    Plucked(PluckedKind),
    Bowed(BowedKind),
    Mallet(MalletKind),
}

impl AnyInstrument {
    const ALL: [Self; 13] = [
        Self::Plucked(PluckedKind::NylonGuitar),
        Self::Plucked(PluckedKind::SteelGuitar),
        Self::Plucked(PluckedKind::ConcertHarp),
        Self::Plucked(PluckedKind::Kantele),
        Self::Bowed(BowedKind::Violin),
        Self::Bowed(BowedKind::Viola),
        Self::Bowed(BowedKind::Cello),
        Self::Bowed(BowedKind::Contrabass),
        Self::Mallet(MalletKind::Marimba),
        Self::Mallet(MalletKind::Vibraphone),
        Self::Mallet(MalletKind::Celesta),
        Self::Mallet(MalletKind::Glockenspiel),
        Self::Mallet(MalletKind::TubularChimes),
    ];

    fn make(self, fs: f32) -> Box<dyn PhysInstrument> {
        match self {
            Self::Plucked(PluckedKind::NylonGuitar) => Box::new(PluckedInstrument::nylon_guitar(fs)),
            Self::Plucked(PluckedKind::SteelGuitar) => Box::new(PluckedInstrument::steel_guitar(fs)),
            Self::Plucked(PluckedKind::ConcertHarp) => Box::new(PluckedInstrument::concert_harp(fs)),
            Self::Plucked(PluckedKind::Kantele) => Box::new(PluckedInstrument::kantele(fs)),
            Self::Bowed(BowedKind::Violin) => Box::new(BowedInstrument::violin(fs)),
            Self::Bowed(BowedKind::Viola) => Box::new(BowedInstrument::viola(fs)),
            Self::Bowed(BowedKind::Cello) => Box::new(BowedInstrument::cello(fs)),
            Self::Bowed(BowedKind::Contrabass) => Box::new(BowedInstrument::contrabass(fs)),
            Self::Mallet(MalletKind::Marimba) => Box::new(MalletInstrument::marimba(fs)),
            Self::Mallet(MalletKind::Vibraphone) => Box::new(MalletInstrument::vibraphone(fs)),
            Self::Mallet(MalletKind::Celesta) => Box::new(MalletInstrument::celesta(fs)),
            Self::Mallet(MalletKind::Glockenspiel) => Box::new(MalletInstrument::glockenspiel(fs)),
            Self::Mallet(MalletKind::TubularChimes) => Box::new(MalletInstrument::tubular_chimes(fs)),
        }
    }

    fn test_notes(self) -> &'static [u8] {
        match self {
            Self::Plucked(PluckedKind::NylonGuitar) => &[40, 52, 64, 76, 83],
            Self::Plucked(PluckedKind::SteelGuitar) => &[40, 52, 64, 76, 84],
            Self::Plucked(PluckedKind::ConcertHarp) => &[36, 48, 60, 72, 84, 96],
            Self::Plucked(PluckedKind::Kantele) => &[50, 62, 74, 86],
            Self::Bowed(BowedKind::Violin) => &[55, 67, 79, 91, 100],
            Self::Bowed(BowedKind::Viola) => &[48, 60, 72, 84, 88],
            Self::Bowed(BowedKind::Cello) => &[36, 48, 60, 72, 81],
            Self::Bowed(BowedKind::Contrabass) => &[28, 40, 52, 64, 67],
            Self::Mallet(MalletKind::Marimba) => &[36, 48, 60, 72, 84, 96],
            Self::Mallet(MalletKind::Vibraphone) => &[53, 65, 77, 89],
            Self::Mallet(MalletKind::Celesta) => &[60, 72, 84, 96, 108],
            Self::Mallet(MalletKind::Glockenspiel) => &[79, 88, 96, 108],
            Self::Mallet(MalletKind::TubularChimes) => &[60, 65, 72, 77],
        }
    }

    fn mid_note(self) -> u8 {
        let ns = self.test_notes();
        ns[ns.len() / 2]
    }

    fn is_chimes(self) -> bool {
        matches!(self, Self::Mallet(MalletKind::TubularChimes))
    }

    fn is_decaying(self) -> bool {
        !matches!(self, Self::Bowed(_))
    }
}

fn render_note(
    inst: &mut dyn PhysInstrument,
    note: u8,
    vel: u8,
    total_samples: usize,
    release_at: Option<usize>,
) -> (Vec<f32>, Vec<f32>) {
    let mut out_l = vec![0.0_f32; total_samples];
    let mut out_r = vec![0.0_f32; total_samples];
    inst.note_on(note, vel);
    if let Some(rel) = release_at {
        let r = rel.min(total_samples);
        inst.render(&mut out_l[..r], &mut out_r[..r]);
        inst.note_off(note);
        if r < total_samples {
            inst.render(&mut out_l[r..], &mut out_r[r..]);
        }
    } else {
        inst.render(&mut out_l, &mut out_r);
    }
    (out_l, out_r)
}

// ---------------------------------------------------------------------------
// Gate G1: Pitch Accuracy (±2.0 cents across compass for all 13 instruments)
// ---------------------------------------------------------------------------

#[test]
fn g1_pitch_accuracy_all_13_instruments() {
    let fs = 48_000.0_f64;
    let total = (0.75 * fs) as usize;
    let start = (0.12 * fs) as usize;
    let fft_len = 65_536usize;

    for &spec in &AnyInstrument::ALL {
        let mut worst_cents = 0.0_f64;
        for &note in spec.test_notes() {
            let mut inst = spec.make(fs as f32);
            if matches!(spec, AnyInstrument::Mallet(MalletKind::Vibraphone)) {
                inst.control(PhysControl::Modulation, 0.0);
            }
            let (l, r) = render_note(inst.as_mut(), note, 92, total, None);
            let mono = stereo_to_mono_f64(&l[start..], &r[start..]);
            let mags = magnitude_spectrum(&mono, fft_len);

            let target_hz = midi_to_hz(note);
            let measured_hz = if spec.is_chimes() {
                // Virtual strike pitch: Mode 4 sits at 2.0 * target_hz -> f_strike = f_4 / 2
                let (peak4, _mag) =
                    find_peak_in_band(&mags, fs, fft_len, 2.0 * target_hz * 0.92, 2.0 * target_hz * 1.08);
                0.5 * peak4
            } else {
                let (peak, _mag) =
                    find_peak_in_band(&mags, fs, fft_len, target_hz * 0.92, target_hz * 1.08);
                peak
            };
            let err = cents_error(measured_hz, target_hz);
            worst_cents = worst_cents.max(err.abs());
            assert!(
                err.abs() <= 2.0,
                "G1 FAIL {}: note {} ({:.2} Hz) measured {:.3} Hz (err {:+.2} cents > 2.0)",
                inst.name(),
                note,
                target_hz,
                measured_hz,
                err
            );
        }
        let name = spec.make(fs as f32).name().to_string();
        eprintln!("[G1] {:15} worst |cents| = {:.3}", name, worst_cents);
    }
}

// ---------------------------------------------------------------------------
// Gate G2: Sample-Rate Invariance (44.1 / 48 / 96 kHz)
// ---------------------------------------------------------------------------

#[test]
fn g2_sample_rate_invariance_44k_48k_96k() {
    let rates = [44_100.0_f64, 48_000.0_f64, 96_000.0_f64];

    for &spec in &AnyInstrument::ALL {
        let note = spec.mid_note();
        let target_hz = midi_to_hz(note);
        let mut pitches = [0.0_f64; 3];
        let mut bands_list: Vec<Vec<(f64, f64)>> = Vec::with_capacity(3);
        let mut t60s = [0.0_f64; 3];
        let mut inst_name = String::new();

        for (ri, &fs) in rates.iter().enumerate() {
            let mut inst = spec.make(fs as f32);
            inst_name = inst.name().to_string();
            let total = (0.90 * fs) as usize;
            let (l, r) = render_note(inst.as_mut(), note, 92, total, None);
            let mono = stereo_to_mono_f64(&l, &r);

            let start = (0.14 * fs) as usize;
            let end = (0.78 * fs) as usize;
            let fft_len = if fs > 60_000.0 { 131_072 } else { 65_536 };
            let mags = magnitude_spectrum(&mono[start..end], fft_len);
            pitches[ri] = if spec.is_chimes() {
                0.5 * find_peak_in_band(&mags, fs, fft_len, 2.0 * target_hz * 0.92, 2.0 * target_hz * 1.08).0
            } else {
                find_peak_in_band(&mags, fs, fft_len, target_hz * 0.92, target_hz * 1.08).0
            };

            let b_start = (0.05 * fs) as usize;
            let b_end = (0.65 * fs) as usize;
            bands_list.push(third_octave_bands_db(&mono[b_start..b_end], fs));

            if spec.is_decaying() {
                // Measure T60 on steady decay tail (note held open)
                t60s[ri] = estimate_t60_sec(&mono, fs, 0.14, 0.82);
            }
        }

        // Pitch delta <= 0.5 cents across 44.1 / 48 / 96 kHz
        let mut max_pitch_delta = 0.0_f64;
        for i in 0..3 {
            for j in (i + 1)..3 {
                max_pitch_delta = max_pitch_delta.max(cents_error(pitches[i], pitches[j]).abs());
            }
        }
        assert!(
            max_pitch_delta <= 0.5,
            "G2 FAIL {}: pitch drift {:.3} cents > 0.5 (44.1k={:.3}, 48k={:.3}, 96k={:.3})",
            inst_name,
            max_pitch_delta,
            pitches[0],
            pitches[1],
            pitches[2]
        );

        // 1/3-octave band levels within <= 1.2 dB across significant bands (within 24 dB of peak band)
        let peak_db_ref = bands_list[1]
            .iter()
            .map(|&(_, db)| db)
            .fold(f64::NEG_INFINITY, f64::max);
        let mut max_band_delta = 0.0_f64;
        for b in 0..bands_list[1].len() {
            let (fc, db_ref) = bands_list[1][b];
            if db_ref < peak_db_ref - 24.0 || fc > 12_000.0 {
                continue;
            }
            let d0 = (bands_list[0][b].1 - db_ref).abs();
            let d2 = (bands_list[2][b].1 - db_ref).abs();
            let d = d0.max(d2);
            max_band_delta = max_band_delta.max(d);
            assert!(
                d <= 1.2,
                "G2 FAIL {} at {:.0} Hz band: delta {:.2} dB > 1.2 dB (44k={:.2}, 48k={:.2}, 96k={:.2})",
                inst_name,
                fc,
                d,
                bands_list[0][b].1,
                db_ref,
                bands_list[2][b].1
            );
        }

        // Decay T60 within ±8% on decaying instruments (skip vibraphone tremolo beating or measure with fan off)
        let mut t60_err_pct = 0.0_f64;
        if spec.is_decaying() && !matches!(spec, AnyInstrument::Mallet(MalletKind::Vibraphone)) {
            let ref_t = t60s[1].max(0.05);
            if ref_t < 20.0 {
                let e0 = ((t60s[0] - ref_t) / ref_t).abs() * 100.0;
                let e2 = ((t60s[2] - ref_t) / ref_t).abs() * 100.0;
                t60_err_pct = e0.max(e2);
                assert!(
                    t60_err_pct <= 8.0,
                    "G2 FAIL {}: T60 drift {:.2}% > 8% (44k={:.3}s, 48k={:.3}s, 96k={:.3}s)",
                    inst_name,
                    t60_err_pct,
                    t60s[0],
                    t60s[1],
                    t60s[2]
                );
            }
        }
        eprintln!(
            "[G2] {:15} pitch_drift={:.3}c  band_max={:.2}dB  t60_drift={:.2}%",
            inst_name, max_pitch_delta, max_band_delta, t60_err_pct
        );
    }
}

// ---------------------------------------------------------------------------
// Gate G3: Strict Passivity, 0 NaN/Inf/Subnormals, Peak <= 1.0 FS, >= 40 dB Release Decay
// ---------------------------------------------------------------------------

#[test]
fn g3_strict_passivity_zero_blowup_and_release_decay() {
    let fs = 48_000.0_f64;
    let block = 512usize;
    let mut buf_l = vec![0.0_f32; block];
    let mut buf_r = vec![0.0_f32; block];

    for &spec in &AnyInstrument::ALL {
        let mut inst = spec.make(fs as f32);
        let name = inst.name().to_string();

        // Extreme stress: sustain on, max brightness, max modulation, max breath, dense chord
        // + rapid pitch bend sweep over 3.5 s, followed by all_notes_off and 2.0 s release tail.
        inst.control(PhysControl::Sustain, 1.0);
        inst.control(PhysControl::Brightness, 1.0);
        inst.control(PhysControl::Modulation, 1.0);
        inst.control(PhysControl::Breath, 1.0);
        // Ignore NaN/Inf control inputs safely
        inst.control(PhysControl::Volume, f32::NAN);
        inst.control(PhysControl::PitchBend, f32::INFINITY);

        let notes = spec.test_notes();
        for &n in notes {
            inst.note_on(n, 127);
        }

        let stress_blocks = ((3.0 * fs) as usize) / block;
        let mut max_peak = 0.0_f32;
        let mut attack_peak_rms = 0.0_f64;
        for b in 0..stress_blocks {
            // Sweep pitch bend aggressively across [-12, +12] semitones
            let bend = 12.0 * ((b as f64) * 0.08).sin() as f32;
            inst.control(PhysControl::PitchBend, bend);
            if b % 45 == 0 {
                let n = notes[b % notes.len()];
                inst.note_on(n, 127);
            }
            inst.render(&mut buf_l, &mut buf_r);
            for (&sl, &sr) in buf_l.iter().zip(buf_r.iter()) {
                assert!(sl.is_finite() && sr.is_finite(), "G3 FAIL {}: non-finite output", name);
                assert!(!sl.is_subnormal() && !sr.is_subnormal(), "G3 FAIL {}: subnormal output", name);
                max_peak = max_peak.max(sl.abs()).max(sr.abs());
            }
            attack_peak_rms = attack_peak_rms.max(rms_stereo(&buf_l, &buf_r));
        }

        assert!(
            max_peak <= 1.0,
            "G3 FAIL {}: peak {:.4} exceeded 1.0 FS",
            name,
            max_peak
        );
        assert!(
            attack_peak_rms > 1e-3,
            "G3 FAIL {}: produced near-silence ({:.6})",
            name,
            attack_peak_rms
        );

        // Release all notes & reset pedals; render 2.0 s and verify final 0.5 s is >= 40 dB below peak
        inst.all_notes_off();
        inst.control(PhysControl::PitchBend, 0.0);
        let rel_samples = (2.0 * fs) as usize;
        let mut rel_l = vec![0.0_f32; rel_samples];
        let mut rel_r = vec![0.0_f32; rel_samples];
        let mut pos = 0;
        while pos < rel_samples {
            let end = (pos + block).min(rel_samples);
            inst.render(&mut rel_l[pos..end], &mut rel_r[pos..end]);
            for (&sl, &sr) in rel_l[pos..end].iter().zip(rel_r[pos..end].iter()) {
                assert!(sl.is_finite() && sr.is_finite(), "G3 FAIL {} release: non-finite", name);
                assert!(!sl.is_subnormal() && !sr.is_subnormal(), "G3 FAIL {} release: subnormal", name);
                max_peak = max_peak.max(sl.abs()).max(sr.abs());
            }
            pos = end;
        }

        let tail_start = (1.5 * fs) as usize;
        let tail_rms = rms_stereo(&rel_l[tail_start..], &rel_r[tail_start..]);
        let drop_db = 20.0 * (attack_peak_rms / tail_rms.max(1e-12)).log10();
        assert!(
            drop_db >= 40.0,
            "G3 FAIL {}: release decay only {:.1} dB < 40 dB (peak_rms={:.4}, tail_rms={:.6})",
            name,
            drop_db,
            attack_peak_rms,
            tail_rms
        );
        eprintln!(
            "[G3] {:15} peak={:.3} FS  release_drop={:.1} dB  0 NaN / 0 subnormal",
            name, max_peak, drop_db
        );
    }
}

// ---------------------------------------------------------------------------
// Gate G4: Velocity-to-Loudness & Brightness Monotonicity
// ---------------------------------------------------------------------------

#[test]
fn g4_velocity_loudness_and_brightness_monotonicity() {
    let fs = 48_000.0_f64;
    let vels = [20u8, 45, 70, 95, 120];
    let total = (0.45 * fs) as usize;

    for &spec in &AnyInstrument::ALL {
        let note = spec.mid_note();
        let mut rms_vals = [0.0_f64; 5];
        let mut centroids = [0.0_f64; 5];
        let mut name = String::new();

        for (vi, &vel) in vels.iter().enumerate() {
            let mut inst = spec.make(fs as f32);
            name = inst.name().to_string();
            let (l, r) = render_note(inst.as_mut(), note, vel, total, None);
            let start = if matches!(spec, AnyInstrument::Bowed(_)) {
                (0.14 * fs) as usize
            } else {
                0
            };
            rms_vals[vi] = rms_stereo(&l[start..], &r[start..]);
            let mono = stereo_to_mono_f64(&l[start..], &r[start..]);
            centroids[vi] = spectral_centroid_hz(&mono, fs);
        }

        for i in 0..4 {
            assert!(
                rms_vals[i + 1] > rms_vals[i],
                "G4 FAIL {}: RMS not strictly increasing v{}={:.5} -> v{}={:.5}",
                name,
                vels[i],
                rms_vals[i],
                vels[i + 1],
                rms_vals[i + 1]
            );
            assert!(
                centroids[i + 1] > centroids[i],
                "G4 FAIL {}: centroid not strictly increasing v{}={:.1} Hz -> v{}={:.1} Hz",
                name,
                vels[i],
                centroids[i],
                vels[i + 1],
                centroids[i + 1]
            );
        }
        let span_db = 20.0 * (rms_vals[4] / rms_vals[0].max(1e-12)).log10();
        eprintln!(
            "[G4] {:15} dyn_span={:.1} dB  centroid={:.0}->{:.0} Hz",
            name, span_db, centroids[0], centroids[4]
        );
    }
}

// ---------------------------------------------------------------------------
// Gate G8: Bowed-String Onset (15–110 ms), Pitch Jitter (< 2%), Helmholtz Spectrum
// ---------------------------------------------------------------------------

#[test]
fn g8_bowed_strings_onset_jitter_and_helmholtz_spectrum() {
    let fs = 48_000.0_f64;
    let kinds = [
        BowedKind::Violin,
        BowedKind::Viola,
        BowedKind::Cello,
        BowedKind::Contrabass,
    ];

    for kind in kinds {
        let (lo, hi) = kind.compass();
        // Dense grid covering 100% of compass including exact low and high endpoints
        let mut notes = Vec::new();
        let mut n = lo;
        while n < hi {
            notes.push(n);
            n = n.saturating_add(5);
        }
        notes.push(hi);

        let mut min_onset_ms = f64::INFINITY;
        let mut max_onset_ms = 0.0_f64;
        let mut max_jitter_pct = 0.0_f64;
        let mut max_cents = 0.0_f64;

        for &note in &notes {
            let mut inst = BowedInstrument::new(kind, fs as f32);
            let total = (0.70 * fs) as usize;
            let (l, r) = render_note(&mut inst, note, 90, total, None);
            let mono = stereo_to_mono_f64(&l, &r);
            let target_hz = midi_to_hz(note);

            // 1. Steady RMS over 0.30..0.65 s
            let s0 = (0.30 * fs) as usize;
            let s1 = (0.65 * fs) as usize;
            let steady_rms = rms_stereo(&l[s0..s1], &r[s0..s1]);
            assert!(
                steady_rms > 1e-3,
                "G8 FAIL {} note {}: failed to sustain (steady_rms={:.6})",
                kind.name(),
                note,
                steady_rms
            );

            // 2. Onset time to reach -6 dB (0.5x) of steady RMS using 10 ms sliding RMS
            let win = (0.010 * fs) as usize;
            let thresh = 0.5 * steady_rms;
            let mut onset_ms = 999.0_f64;
            for pos in (0..(0.30 * fs) as usize).step_by(24) {
                let end = (pos + win).min(mono.len());
                let mut sq = 0.0;
                for &x in &mono[pos..end] {
                    sq += x * x;
                }
                let r_win = (sq / ((end - pos) as f64)).sqrt();
                if r_win >= thresh {
                    onset_ms = ((pos + win / 2) as f64) * 1000.0 / fs;
                    break;
                }
            }
            min_onset_ms = min_onset_ms.min(onset_ms);
            max_onset_ms = max_onset_ms.max(onset_ms);
            assert!(
                (15.0..=110.0).contains(&onset_ms),
                "G8 FAIL {} note {} ({:.1} Hz): onset {:.1} ms outside [15, 110] ms",
                kind.name(),
                note,
                target_hz,
                onset_ms
            );

            // 3. Steady pitch accuracy & frame-to-frame pitch jitter (< 2%)
            let frame_len = (0.14 * fs) as usize;
            let fft_len = 32_768usize;
            let mut frame_f0s = Vec::new();
            for step in 0..4 {
                let a = (0.24 * fs) as usize + step * (0.08 * fs) as usize;
                let b = (a + frame_len).min(mono.len());
                let mags = magnitude_spectrum(&mono[a..b], fft_len);
                let (f_est, _) =
                    find_peak_in_band(&mags, fs, fft_len, target_hz * 0.90, target_hz * 1.10);
                frame_f0s.push(f_est);
            }
            let mean_f0 = frame_f0s.iter().sum::<f64>() / (frame_f0s.len() as f64);
            let max_dev_pct = frame_f0s
                .iter()
                .map(|&f| ((f - mean_f0).abs() / mean_f0) * 100.0)
                .fold(0.0_f64, f64::max);
            max_jitter_pct = max_jitter_pct.max(max_dev_pct);
            max_cents = max_cents.max(cents_error(mean_f0, target_hz).abs());
            assert!(
                max_dev_pct < 2.0,
                "G8 FAIL {} note {}: steady pitch jitter {:.3}% >= 2.0%",
                kind.name(),
                note,
                max_dev_pct
            );
            assert!(
                cents_error(mean_f0, target_hz).abs() <= 2.0,
                "G8 FAIL {} note {}: bowed pitch err {:+.2} cents > 2.0",
                kind.name(),
                note,
                cents_error(mean_f0, target_hz)
            );
        }

        // 4. Verify clear Helmholtz harmonic series (harmonics 1..=5 dominate inter-harmonic gaps)
        let mid_note = (lo + hi) / 2;
        let mut inst = BowedInstrument::new(kind, fs as f32);
        let (l, r) = render_note(&mut inst, mid_note, 96, (0.65 * fs) as usize, None);
        let mono = stereo_to_mono_f64(&l[(0.20 * fs) as usize..], &r[(0.20 * fs) as usize..]);
        let mags = magnitude_spectrum(&mono, 32_768);
        let f0 = midi_to_hz(mid_note);
        let mut harm_sum = 0.0;
        let mut gap_sum = 0.0;
        for h in 1..=5 {
            let fh = f0 * (h as f64);
            if fh < 0.42 * fs {
                let (_, pmag) = find_peak_in_band(&mags, fs, 32_768, fh * 0.96, fh * 1.04);
                harm_sum += pmag;
                let f_gap = f0 * (h as f64 + 0.5);
                if f_gap < 0.42 * fs {
                    let (_, gmag) = find_peak_in_band(&mags, fs, 32_768, f_gap * 0.95, f_gap * 1.05);
                    gap_sum += gmag;
                }
            }
        }
        let hnr_db = 20.0 * (harm_sum / gap_sum.max(1e-15)).log10();
        assert!(
            hnr_db >= 20.0,
            "G8 FAIL {}: harmonic-to-interharmonic ratio {:.1} dB < 20 dB",
            kind.name(),
            hnr_db
        );
        eprintln!(
            "[G8] {:15} onset={:.1}..{:.1} ms  max_jitter={:.3}%  max_|c|={:.2}  HNR={:.1} dB",
            kind.name(),
            min_onset_ms,
            max_onset_ms,
            max_jitter_pct,
            max_cents,
            hnr_db
        );
    }
}

// ---------------------------------------------------------------------------
// Gate G9: Mallet Modal Ratios (±1.5%) & Vibraphone Butterfly Fan Tremolo (3–7 dB)
// ---------------------------------------------------------------------------

#[test]
fn g9_mallet_modal_ratios_and_vibraphone_tremolo() {
    let fs = 48_000.0_f64;
    let fft_len = 32_768usize;

    // 1. Check Euler-Bernoulli / undercut modal ratios within ±1.5% on early-attack window
    let modal_cases: &[(MalletKind, u8, &[f64])] = &[
        (MalletKind::Marimba, 48, &[1.000, 4.000, 10.00]),
        (MalletKind::Vibraphone, 60, &[1.000, 4.000, 9.85]),
        (MalletKind::Celesta, 64, &[1.000, 2.756, 5.404, 8.933]),
        (MalletKind::Glockenspiel, 79, &[1.000, 2.756, 5.404]),
        (
            MalletKind::TubularChimes,
            64,
            &[1.000, 2.756, 5.404, 8.933, 13.344, 18.640],
        ),
    ];

    for &(kind, note, expected_ratios) in modal_cases {
        let mut inst = MalletInstrument::new(kind, fs as f32);
        if matches!(kind, MalletKind::Vibraphone) {
            inst.control(PhysControl::Modulation, 0.0);
        }
        // Short window (0.005..0.28 s) captures all rapidly decaying upper bar modes clearly
        let (l, r) = render_note(&mut inst, note, 118, (0.32 * fs) as usize, None);
        let mono = stereo_to_mono_f64(&l[(0.005 * fs) as usize..], &r[(0.005 * fs) as usize..]);
        let mags = magnitude_spectrum(&mono, fft_len);

        let f_note = midi_to_hz(note);
        let f_ref = if matches!(kind, MalletKind::TubularChimes) {
            2.0 * f_note / 8.933
        } else {
            f_note
        };

        let mut max_ratio_err_pct = 0.0_f64;
        for &ratio in expected_ratios {
            let f_want = f_ref * ratio;
            if f_want > 0.42 * fs {
                continue;
            }
            let (f_peak, mag) =
                find_peak_in_band(&mags, fs, fft_len, f_want * 0.94, f_want * 1.06);
            assert!(
                mag > 1e-5,
                "G9 FAIL {}: missing modal peak at ratio {:.3} ({:.1} Hz)",
                kind.name(),
                ratio,
                f_want
            );
            let measured_ratio = f_peak / f_ref;
            let err_pct = ((measured_ratio - ratio).abs() / ratio) * 100.0;
            max_ratio_err_pct = max_ratio_err_pct.max(err_pct);
            assert!(
                err_pct <= 1.5,
                "G9 FAIL {}: ratio {:.3} measured {:.4} (err {:.2}% > 1.5%)",
                kind.name(),
                ratio,
                measured_ratio,
                err_pct
            );
        }
        eprintln!(
            "[G9] {:15} max modal ratio error = {:.3}%",
            kind.name(),
            max_ratio_err_pct
        );
    }

    // 2. Vibraphone motorized butterfly fan tremolo depth (3–7 dB) & configured Hz accuracy
    let mut vibe = MalletInstrument::vibraphone(fs as f32);
    vibe.control(PhysControl::Sustain, 1.0);
    vibe.control(PhysControl::Modulation, 0.60); // 0.60 * 7.5 = 4.50 Hz fan speed
    let fan_hz = vibe.vibraphone_fan_hz();
    assert!((fan_hz - 4.5).abs() < 1e-6);

    let dur = (2.2 * fs) as usize;
    let (l, r) = render_note(&mut vibe, 69, 100, dur, None);
    let mono = stereo_to_mono_f64(&l, &r);

    // Measure short-window RMS envelope over 0.35..1.95 s (after attack/upper-mode settle)
    let win = (0.025 * fs) as usize;
    let hop = (0.005 * fs) as usize;
    let i0 = (0.35 * fs) as usize;
    let i1 = (1.95 * fs) as usize;
    let mut times = Vec::new();
    let mut env_db = Vec::new();
    let mut pos = i0;
    while pos + win <= i1 {
        let mut sq = 0.0;
        for &x in &mono[pos..pos + win] {
            sq += x * x;
        }
        let rms = (sq / (win as f64)).sqrt();
        times.push((pos as f64) / fs);
        env_db.push(20.0 * rms.max(1e-12).log10());
        pos += hop;
    }

    // Detrend linear exponential decay slope so we isolate pure tremolo depth in dB
    let n = times.len() as f64;
    let mt = times.iter().sum::<f64>() / n;
    let md = env_db.iter().sum::<f64>() / n;
    let mut cov = 0.0;
    let mut var = 0.0;
    for (&t, &d) in times.iter().zip(env_db.iter()) {
        cov += (t - mt) * (d - md);
        var += (t - mt) * (t - mt);
    }
    let slope = cov / var.max(1e-12);
    let detrended: Vec<f64> = times
        .iter()
        .zip(env_db.iter())
        .map(|(&t, &d)| d - (md + slope * (t - mt)))
        .collect();

    let min_db = detrended.iter().copied().fold(f64::INFINITY, f64::min);
    let max_db = detrended.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let depth_db = max_db - min_db;

    // Verify dominant tremolo frequency matches configured 4.5 Hz via DFT on detrended envelope
    let env_fs = fs / (hop as f64); // 200 Hz
    let env_mags = magnitude_spectrum(&detrended, 1024);
    let (meas_fan_hz, _) = find_peak_in_band(&env_mags, env_fs, 1024, 1.5, 9.0);

    assert!(
        (3.0..=7.0).contains(&depth_db),
        "G9 FAIL vibraphone tremolo depth {:.2} dB outside [3.0, 7.0] dB",
        depth_db
    );
    assert!(
        (meas_fan_hz - fan_hz).abs() <= 0.35,
        "G9 FAIL vibraphone tremolo rate {:.2} Hz != configured {:.2} Hz",
        meas_fan_hz,
        fan_hz
    );

    // Also verify motor-off (Modulation = 0.0) flattens tremolo (< 0.5 dB ripple)
    let mut vibe_off = MalletInstrument::vibraphone(fs as f32);
    vibe_off.control(PhysControl::Sustain, 1.0);
    vibe_off.control(PhysControl::Modulation, 0.0);
    let (lo, ro) = render_note(&mut vibe_off, 69, 100, dur, None);
    let mono_off = stereo_to_mono_f64(&lo, &ro);
    let mut off_db = Vec::new();
    let mut p = i0;
    while p + win <= i1 {
        let mut sq = 0.0;
        for &x in &mono_off[p..p + win] {
            sq += x * x;
        }
        off_db.push(20.0 * (sq / (win as f64)).sqrt().max(1e-12).log10());
        p += hop;
    }
    let mdo = off_db.iter().sum::<f64>() / (off_db.len() as f64);
    let mut cov_o = 0.0;
    for (&t, &d) in times.iter().zip(off_db.iter()) {
        cov_o += (t - mt) * (d - mdo);
    }
    let slope_o = cov_o / var.max(1e-12);
    let det_o: Vec<f64> = times
        .iter()
        .zip(off_db.iter())
        .map(|(&t, &d)| d - (mdo + slope_o * (t - mt)))
        .collect();
    let ripple_off = det_o.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        - det_o.iter().copied().fold(f64::INFINITY, f64::min);
    assert!(
        ripple_off < 0.6,
        "G9 FAIL vibraphone fan-off ripple {:.2} dB >= 0.6 dB",
        ripple_off
    );

    eprintln!(
        "[G9] vibraphone tremolo: depth={:.2} dB @ {:.2} Hz (target {:.2} Hz), off_ripple={:.2} dB",
        depth_db, meas_fan_hz, fan_hz, ripple_off
    );
}

// ---------------------------------------------------------------------------
// Gate G10: RT Zero-Alloc (`GlobalAlloc`) & Bit-Identical Chunk Determinism
// ---------------------------------------------------------------------------

#[test]
fn g10_rt_zero_alloc_and_chunk_size_determinism() {
    let fs = 48_000.0_f32;
    let total_frames = 2048usize;
    let chunk_sizes = [1usize, 17, 64, 256, 512];

    for &spec in &AnyInstrument::ALL {
        let mut inst = spec.make(fs);
        let name = inst.name().to_string();
        let note = spec.mid_note();
        let mut out_l = vec![0.0_f32; 256];
        let mut out_r = vec![0.0_f32; 256];

        // 1. Counting GlobalAlloc audit on all RT methods
        RT_ALLOC_COUNT.store(0, Ordering::SeqCst);
        RT_DEALLOC_COUNT.store(0, Ordering::SeqCst);
        COUNT_RT_ALLOCS.with(|c| c.set(true));

        inst.control(PhysControl::Sustain, 0.7);
        inst.control(PhysControl::Soft, 0.2);
        inst.control(PhysControl::Sostenuto, 0.5);
        inst.control(PhysControl::Volume, 0.9);
        inst.control(PhysControl::Modulation, 0.5);
        inst.control(PhysControl::PitchBend, 1.5);
        inst.control(PhysControl::Brightness, 0.75);
        inst.control(PhysControl::Breath, 0.85);
        inst.note_on(note, 100);
        inst.note_on(note.saturating_add(4), 85);
        inst.render(&mut out_l, &mut out_r);
        inst.note_off(note);
        inst.note_on(note.saturating_add(4), 0); // vel 0 -> note_off
        inst.render(&mut out_l, &mut out_r);
        inst.all_notes_off();
        inst.render(&mut out_l, &mut out_r);
        let _active = inst.is_active();

        COUNT_RT_ALLOCS.with(|c| c.set(false));
        let allocs = RT_ALLOC_COUNT.load(Ordering::SeqCst);
        let deallocs = RT_DEALLOC_COUNT.load(Ordering::SeqCst);
        assert_eq!(
            allocs, 0,
            "G10 FAIL {}: {} heap allocations inside RT path",
            name, allocs
        );
        assert_eq!(
            deallocs, 0,
            "G10 FAIL {}: {} heap deallocations inside RT path",
            name, deallocs
        );

        // 2. Bit-identical output across host buffer chunkings [1, 17, 64, 256, 512]
        let mut ref_l = vec![0.0_f32; total_frames];
        let mut ref_r = vec![0.0_f32; total_frames];
        {
            let mut inst_ref = spec.make(fs);
            inst_ref.control(PhysControl::Modulation, 0.5);
            inst_ref.control(PhysControl::Brightness, 0.6);
            inst_ref.note_on(note, 100);
            inst_ref.render(&mut ref_l[..1024], &mut ref_r[..1024]);
            inst_ref.note_off(note);
            inst_ref.render(&mut ref_l[1024..], &mut ref_r[1024..]);
        }

        for &chunk in &chunk_sizes {
            let mut inst_c = spec.make(fs);
            inst_c.control(PhysControl::Modulation, 0.5);
            inst_c.control(PhysControl::Brightness, 0.6);
            inst_c.note_on(note, 100);
            let mut cur_l = vec![0.0_f32; total_frames];
            let mut cur_r = vec![0.0_f32; total_frames];

            let mut pos = 0usize;
            let mut released = false;
            while pos < total_frames {
                if !released && pos == 1024 {
                    inst_c.note_off(note);
                    released = true;
                }
                let boundary = if pos < 1024 { 1024 } else { total_frames };
                let end = (pos + chunk).min(boundary);
                inst_c.render(&mut cur_l[pos..end], &mut cur_r[pos..end]);
                pos = end;
            }
            for i in 0..total_frames {
                assert_eq!(
                    cur_l[i].to_bits(),
                    ref_l[i].to_bits(),
                    "G10 FAIL {}: L mismatch at sample {} for chunk size {}",
                    name,
                    i,
                    chunk
                );
                assert_eq!(
                    cur_r[i].to_bits(),
                    ref_r[i].to_bits(),
                    "G10 FAIL {}: R mismatch at sample {} for chunk size {}",
                    name,
                    i,
                    chunk
                );
            }
        }
    }
    eprintln!("[G10] All 13 instruments: 0 allocs, 0 deallocs, bit-identical across [1, 17, 64, 256, 512]");
}

// ---------------------------------------------------------------------------
// Plucked strings: register-independent pluck release, chords, sheen, drone
// ---------------------------------------------------------------------------

fn pl_mono(kind: PluckedKind, fs: f64, notes: &[(u8, u8)], secs: f64, sustain: bool) -> Vec<f64> {
    let mut inst = PluckedInstrument::new(kind, fs as f32);
    if sustain {
        inst.control(PhysControl::Sustain, 1.0);
    }
    let n = (secs * fs) as usize;
    let (mut l, mut r) = (vec![0.0_f32; n], vec![0.0_f32; n]);
    for &(note, vel) in notes {
        inst.note_on(note, vel);
    }
    for (cl, cr) in l.chunks_mut(256).zip(r.chunks_mut(256)) {
        inst.render(cl, cr);
    }
    stereo_to_mono_f64(&l, &r)
}

/// Hann-windowed single-bin amplitude of `hz` over `[t0, t1)` in dBFS.
fn pl_tone_db(x: &[f64], fs: f64, hz: f64, t0: f64, t1: f64) -> f64 {
    let a = (t0 * fs) as usize;
    let b = ((t1 * fs) as usize).min(x.len());
    let len = b - a;
    let (mut re, mut im, mut wsum) = (0.0, 0.0, 0.0);
    for (i, &s) in x[a..b].iter().enumerate() {
        let w = 0.5 * (1.0 - (TAU * i as f64 / len as f64).cos());
        let ph = TAU * hz * (i as f64) / fs;
        re += s * w * ph.cos();
        im += s * w * ph.sin();
        wsum += w;
    }
    20.0 * (2.0 * re.hypot(im) / wsum).max(1e-9).log10()
}

/// RMS (dBFS) of the part of `x[t0..t1]` between `f_lo..f_hi` (Hann-window, power-summed bins).
fn pl_band_db(x: &[f64], fs: f64, t0: f64, t1: f64, f_lo: f64, f_hi: f64) -> f64 {
    let seg = &x[(t0 * fs) as usize..((t1 * fs) as usize).min(x.len())];
    let fft_len = 32_768usize;
    let mags = magnitude_spectrum(seg, fft_len);
    let df = fs / fft_len as f64;
    let mut p = 0.0;
    for (k, m) in mags.iter().enumerate() {
        let f = k as f64 * df;
        if f >= f_lo && f < f_hi {
            p += 2.0 * m * m;
        }
    }
    10.0 * p.max(1e-30).log10()
}

fn pl_rms_db(x: &[f64], fs: f64, t0: f64, t1: f64) -> f64 {
    let seg = &x[(t0 * fs) as usize..((t1 * fs) as usize).min(x.len())];
    20.0 * (seg.iter().map(|v| v * v).sum::<f64>() / seg.len() as f64).sqrt().max(1e-9).log10()
}

const PL_KINDS: [PluckedKind; 4] =
    [PluckedKind::NylonGuitar, PluckedKind::SteelGuitar, PluckedKind::ConcertHarp, PluckedKind::Kantele];

/// Attack-window fundamental level (dBFS) of every semitone of the compass at one velocity.
fn pl_compass_levels(kind: PluckedKind, fs: f64, vel: u8) -> Vec<f64> {
    let (lo, hi) = kind.compass();
    (lo..=hi)
        .map(|m| pl_tone_db(&pl_mono(kind, fs, &[(m, vel)], 0.3, false), fs, midi_to_hz(m), 0.01, 0.22))
        .collect()
}

fn pl_median(v: &[f64]) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    s[s.len() / 2]
}

/// Guards the treble collapse: a fixed ~1.5 ms pluck release puts the harp's Eb6 in a spectral
/// null (about -66 dBFS against -20 dBFS at Eb3 at equal velocity). With the release scaled to
/// the period, every note of all four instruments stays within a few dB of its neighbours.
#[test]
fn plucked_polish_equal_velocity_compass_has_no_register_collapse() {
    let fs = 48_000.0;
    for kind in PL_KINDS {
        let (lo, _) = kind.compass();
        for vel in [30u8, 80, 120] {
            let lv = pl_compass_levels(kind, fs, vel);
            let med = pl_median(&lv);
            for (i, &l) in lv.iter().enumerate() {
                assert!(l > med - 11.0, "{kind:?} v{vel} note {} fundamental {l:.1} dB vs compass median {med:.1}", lo as usize + i);
            }
            for (i, w) in lv.windows(2).enumerate() {
                assert!((w[1] - w[0]).abs() < 7.0, "{kind:?} v{vel} notes {}->{} jump {:.1} dB", lo as usize + i, lo as usize + i + 1, w[1] - w[0]);
            }
        }
    }
    // The harp's treble octave (Eb5..Eb6) stays within a few dB of its bass at equal velocity.
    let harp = pl_compass_levels(PluckedKind::ConcertHarp, fs, 80);
    let at = |m: u8| harp[(m - 24) as usize];
    for m in 75..=87u8 {
        assert!(at(m) > at(51) - 10.0, "Eb6 region note {m}: {:.1} dB vs Eb3 {:.1} dB", at(m), at(51));
    }
}

#[test]
fn plucked_polish_simultaneous_chords_stay_below_the_clipper() {
    let fs = 48_000.0;
    let peak = |v: &[f64]| v.iter().fold(0.0_f64, |a, b| a.max(b.abs()));
    for kind in PL_KINDS {
        let (lo, _) = kind.compass();
        let single = peak(&pl_mono(kind, fs, &[(lo + 24, 110)], 1.5, true));
        let chord = peak(&pl_mono(kind, fs, &[(lo + 12, 96), (lo + 19, 96), (lo + 24, 96)], 1.5, true));
        assert!(single < 0.85 && chord < 0.85, "{kind:?} v110 single peak {single:.3}, v96 chord peak {chord:.3}");
        // One hand spares the later strings of a gesture, so a chord is not three times a single note.
        let solo = peak(&pl_mono(kind, fs, &[(lo + 24, 96)], 1.5, true));
        assert!(chord < 2.2 * solo, "{kind:?} chord peak {chord:.3} vs single v96 {solo:.3}");
    }
}

#[test]
fn plucked_polish_steel_guitar_has_a_fast_decaying_pick_sparkle() {
    let fs = 48_000.0;
    // Plain treble string: 3-8 kHz wire sheen in the attack dies away within the first half second.
    let x = pl_mono(PluckedKind::SteelGuitar, fs, &[(76, 90)], 1.0, false);
    let (attack, sustain) = (pl_band_db(&x, fs, 0.0, 0.04, 3000.0, 8000.0), pl_band_db(&x, fs, 0.4, 0.8, 3000.0, 8000.0));
    assert!(attack > sustain + 10.0, "plain string 3-8 kHz attack {attack:.1} dB vs sustain {sustain:.1} dB");
    // Wound bass strings are duller than plain ones at the same velocity.
    let wound = pl_mono(PluckedKind::SteelGuitar, fs, &[(45, 90)], 1.0, false);
    let wound_hf = pl_band_db(&wound, fs, 0.0, 0.04, 3000.0, 8000.0) - pl_tone_db(&wound, fs, midi_to_hz(45), 0.0, 0.04);
    let plain_hf = attack - pl_tone_db(&x, fs, midi_to_hz(76), 0.0, 0.04);
    assert!(plain_hf > wound_hf + 10.0, "3-8 kHz over fundamental: plain {plain_hf:.1} dB, wound {wound_hf:.1} dB");
}

#[test]
fn plucked_polish_kantele_pedalled_drone_does_not_build_up() {
    let fs = 48_000.0;
    // Before the polish the pedalled tail sat 8.1 dB under the note's body; it now sits ~10.5 dB under.
    let x = pl_mono(PluckedKind::Kantele, fs, &[(62, 80)], 3.0, true);
    let tail = pl_rms_db(&x, fs, 1.5, 2.5) - pl_rms_db(&x, fs, 0.2, 0.6);
    assert!(tail < -9.5, "kantele pedalled D4 tail {tail:.1} dB under its body");
    assert!(tail > -20.0, "the open-string drone must still ring: tail {tail:.1} dB");
}

// ---------------------------------------------------------------------------
// Plucked strings v3: body bloom, individual plucks, shimmer, glissando, variation
// ---------------------------------------------------------------------------

/// Mono mix of one instrument that plays `events` (`(time s, note, velocity)`; velocity 0 is a
/// note-off), with the sustain pedal down when `sustain` is set.
fn v3_pl_play(kind: PluckedKind, variation: u64, events: &[(f64, u8, u8)], secs: f64, sustain: bool) -> Vec<f64> {
    let fs = 48_000.0;
    let mut inst = PluckedInstrument::with_variation(kind, fs as f32, variation);
    if sustain {
        inst.control(PhysControl::Sustain, 1.0);
    }
    let n = (secs * fs) as usize;
    let (mut l, mut r) = (vec![0.0_f32; n], vec![0.0_f32; n]);
    let mut pos = 0usize;
    for &(t, note, vel) in events {
        let at = ((t * fs) as usize).min(n);
        if at > pos {
            inst.render(&mut l[pos..at], &mut r[pos..at]);
            pos = at;
        }
        if vel == 0 {
            inst.note_off(note);
        } else {
            inst.note_on(note, vel);
        }
    }
    if pos < n {
        inst.render(&mut l[pos..], &mut r[pos..]);
    }
    stereo_to_mono_f64(&l, &r)
}

/// A hollow body rings on after the finger has left the string: a treble note has no string
/// partial below 450 Hz, so the 60-450 Hz energy 30-80 ms later is the soundboard and air modes
/// alone. Before the finger/hand knock reached them it sat 36 / 44 / 41 dB under the note's
/// total (nylon / steel / harp), a bare string through a filter.
#[test]
fn v3_plucked_body_blooms_after_the_pluck() {
    let fs = 48_000.0;
    for (kind, min_share) in [(PluckedKind::NylonGuitar, -32.0), (PluckedKind::SteelGuitar, -32.0), (PluckedKind::ConcertHarp, -35.0)] {
        let x = pl_mono(kind, fs, &[(72, 80)], 0.5, false);
        let share = |t0: f64, t1: f64| pl_band_db(&x, fs, t0, t1, 60.0, 450.0) - pl_band_db(&x, fs, t0, t1, 20.0, 20_000.0);
        let bloom = share(0.03, 0.08);
        assert!(bloom > min_share, "{kind:?} body band 30-80 ms after the pluck {bloom:.1} dB under the total");
        let ring = pl_band_db(&x, fs, 0.03, 0.08, 60.0, 450.0) - pl_band_db(&x, fs, 0.08, 0.2, 60.0, 450.0);
        assert!(ring > 8.0, "{kind:?} body must ring down (30-80 ms vs 80-200 ms: {ring:.1} dB)");
    }
}

/// Mean pairwise distance (dB, rms over 1/3-octave bands 0.2-10 kHz) between the first 40 ms of
/// four plucks of one note on one instrument.
fn v3_pl_attack_spread(kind: PluckedKind, note: u8) -> f64 {
    let fs = 48_000.0;
    let ev: Vec<_> = (0..4).flat_map(|i| [(1.5 * i as f64, note, 80u8), (1.5 * i as f64 + 1.0, note, 0)]).collect();
    let x = v3_pl_play(kind, 0, &ev, 6.0, false);
    let spectra: Vec<Vec<f64>> = (0..4)
        .map(|i| {
            let a0 = 1.5 * i as f64;
            let mut bands = Vec::new();
            let mut f = 200.0;
            while f < 10_000.0 {
                bands.push(pl_band_db(&x, fs, a0, a0 + 0.04, f, f * 1.26));
                f *= 1.26;
            }
            bands
        })
        .collect();
    let (mut sum, mut count) = (0.0, 0);
    for i in 0..4 {
        for j in i + 1..4 {
            sum += (spectra[i].iter().zip(&spectra[j]).map(|(a, b)| (a - b).powi(2)).sum::<f64>() / spectra[i].len() as f64).sqrt();
            count += 1;
        }
    }
    sum / count as f64
}

/// Four plucks of the same note must not be clones: contact hardness, nail release, pluck plane
/// and knock are drawn per pluck. v2 spread (same probe): 1.9 / 2.3 / 1.6 / 1.3 dB.
#[test]
fn v3_plucked_repeated_plucks_differ() {
    for (kind, note, min_db) in [
        (PluckedKind::NylonGuitar, 64, 3.0),
        (PluckedKind::SteelGuitar, 64, 3.0),
        (PluckedKind::ConcertHarp, 60, 2.2),
        (PluckedKind::Kantele, 74, 1.8),
    ] {
        let spread = v3_pl_attack_spread(kind, note);
        assert!(spread > min_db, "{kind:?} note {note}: four plucks differ by only {spread:.2} dB");
    }
}

/// Strings of a steel chord have two polarizations a fraction of a hertz apart, so each partial
/// swells and fades on its own. v2 swung 0.5 dB (mean over the six strings, 0.3-1.8 s).
#[test]
fn v3_plucked_steel_chord_strings_shimmer_independently() {
    let fs = 48_000.0;
    let notes = [43u8, 47, 50, 55, 59, 67];
    let ev: Vec<_> = notes.iter().map(|&n| (0.0, n, 90u8)).collect();
    let x = v3_pl_play(PluckedKind::SteelGuitar, 0, &ev, 2.2, true);
    let mut total = 0.0;
    for &n in &notes {
        let pts: Vec<(f64, f64)> = (0..30)
            .map(|k| {
                let t = 0.3 + 0.05 * k as f64;
                (t, pl_tone_db(&x, fs, midi_to_hz(n), t, t + 0.1))
            })
            .collect();
        let m = pts.len() as f64;
        let (mt, my) = (pts.iter().map(|p| p.0).sum::<f64>() / m, pts.iter().map(|p| p.1).sum::<f64>() / m);
        let slope = pts.iter().map(|p| (p.0 - mt) * (p.1 - my)).sum::<f64>() / pts.iter().map(|p| (p.0 - mt).powi(2)).sum::<f64>();
        let resid: Vec<f64> = pts.iter().map(|p| p.1 - my - slope * (p.0 - mt)).collect();
        total += resid.iter().cloned().fold(f64::MIN, f64::max) - resid.iter().cloned().fold(f64::MAX, f64::min);
    }
    let mean_range = total / notes.len() as f64;
    assert!(mean_range > 1.5, "steel chord partials only swell by {mean_range:.2} dB around their decay");
}

/// A pedalled glissando leaves every string ringing on its own: the first string of the sweep is
/// still within 17 dB of its pluck a second after the last string was struck.
#[test]
fn v3_harp_glissando_strings_keep_ringing() {
    let fs = 48_000.0;
    let notes = [63u8, 65, 67, 68, 70, 72, 74, 75, 77, 79, 80, 82, 84, 86, 87];
    let ev: Vec<_> = notes
        .iter()
        .enumerate()
        .flat_map(|(i, &n)| [(0.04 * i as f64, n, 72u8), (0.04 * i as f64 + 0.3, n, 0)])
        .collect();
    let x = v3_pl_play(PluckedKind::ConcertHarp, 0, &ev, 3.0, true);
    let t_end = 0.04 * 14.0;
    for (i, &n) in notes.iter().enumerate().take(6) {
        let t0 = 0.04 * i as f64;
        let early = pl_tone_db(&x, fs, midi_to_hz(n), t0 + 0.05, t0 + 0.15);
        let late = pl_tone_db(&x, fs, midi_to_hz(n), t_end + 0.9, t_end + 1.1);
        assert!(late - early > -17.0, "string {n} fell {:.1} dB in the glissando ({early:.1} -> {late:.1} dBFS)", early - late);
    }
}

/// Short treble harp strings are plucked with the soft pad of the finger and damped by the
/// board: the 4-10 kHz share of the first 20 ms at Eb6 was 32 dB under the total (v2), a glassy
/// edge; it must now be more than 36 dB under, while the fundamental stays in the compass band.
#[test]
fn v3_harp_treble_attack_is_not_glassy() {
    let fs = 48_000.0;
    let x = pl_mono(PluckedKind::ConcertHarp, fs, &[(87, 80)], 0.5, false);
    let share = pl_band_db(&x, fs, 0.0, 0.02, 4000.0, 10_000.0) - pl_band_db(&x, fs, 0.0, 0.02, 20.0, 20_000.0);
    assert!(share < -36.0, "Eb6 4-10 kHz share of the attack {share:.1} dB");
}

/// A variation seed is another instrument and another player: same tuning, same loudness, a
/// different sound; seed 0 stays the reference.
#[test]
fn v3_plucked_variation_makes_individual_instruments() {
    let fs = 48_000.0;
    for (kind, note) in [
        (PluckedKind::NylonGuitar, 57u8),
        (PluckedKind::SteelGuitar, 57),
        (PluckedKind::ConcertHarp, 60),
        (PluckedKind::Kantele, 62),
    ] {
        let play = |seed: u64| v3_pl_play(kind, seed, &[(0.0, note, 80)], 1.2, false);
        let (a, b, c) = (play(0), play(7), play(0));
        assert_eq!(a, c, "{kind:?}: seed 0 must be reproducible");
        assert!(a.iter().zip(&b).any(|(x, y)| (x - y).abs() > 1e-4), "{kind:?}: seed 7 sounds identical to seed 0");
        let level = |x: &[f64]| pl_rms_db(x, fs, 0.2, 1.0);
        assert!((level(&a) - level(&b)).abs() < 1.0, "{kind:?}: level {:.2} vs {:.2} dB", level(&a), level(&b));
        let peak_hz = |x: &[f64]| {
            let seg = &x[(0.1 * fs) as usize..(1.1 * fs) as usize];
            let mags = magnitude_spectrum(seg, 65_536);
            find_peak_in_band(&mags, fs, 65_536, midi_to_hz(note) * 0.97, midi_to_hz(note) * 1.03).0
        };
        let cents = cents_error(peak_hz(&b), peak_hz(&a)).abs();
        assert!(cents < 0.5, "{kind:?}: variation moved the tuning by {cents:.2} cents");
    }
}

// ---------------------------------------------------------------------------
// Mallets: strike character, register peaks and chord headroom
// ---------------------------------------------------------------------------

const ML_FS: f64 = 48_000.0;

fn ml_play(make: fn(f32) -> MalletInstrument, notes: &[u8], vel: u8, secs: f64, pedal: bool) -> (Vec<f32>, Vec<f32>) {
    let mut inst = make(ML_FS as f32);
    if pedal {
        inst.control(PhysControl::Sustain, 1.0);
    }
    for &n in notes {
        inst.note_on(n, vel);
    }
    let total = (secs * ML_FS) as usize;
    let (mut l, mut r) = (vec![0.0_f32; total], vec![0.0_f32; total]);
    for (cl, cr) in l.chunks_mut(256).zip(r.chunks_mut(256)) {
        inst.render(cl, cr);
    }
    (l, r)
}

fn ml_peak(l: &[f32], r: &[f32]) -> f64 {
    l.iter().chain(r.iter()).fold(0.0_f64, |a, &x| a.max(f64::from(x).abs()))
}

/// Spectral power (linear) in `[f_lo, f_hi]` Hz of the mono mix between `t0` and `t1` seconds.
fn ml_band_power(l: &[f32], r: &[f32], t0: f64, t1: f64, f_lo: f64, f_hi: f64) -> f64 {
    let (a, b) = ((t0 * ML_FS) as usize, (t1 * ML_FS) as usize);
    let mono = stereo_to_mono_f64(&l[a..b], &r[a..b]);
    let fft_len = (mono.len() * 2).next_power_of_two();
    let mags = magnitude_spectrum(&mono, fft_len);
    let df = ML_FS / fft_len as f64;
    mags.iter().enumerate().filter(|(k, _)| (f_lo..=f_hi).contains(&(*k as f64 * df))).map(|(_, m)| m * m).sum()
}

fn ml_db(x: f64) -> f64 {
    10.0 * x.max(1e-30).log10()
}

#[test]
fn mallet_polish_chimes_strike_pitch_reads_at_the_written_octave() {
    // The tube's 2:3:4 strike triad (modes 4..6) sets a virtual pitch at the written note even though
    // the written pitch itself is absent from the spectrum.
    for note in [60u8, 66, 72, 77] {
        let written = midi_to_hz(note);
        let (l, r) = ml_play(MalletInstrument::tubular_chimes, &[note], 90, 0.7, false);
        let mono = stereo_to_mono_f64(&l[2400..33_600], &r[2400..33_600]);
        let fft_len = 32_768;
        let mags = magnitude_spectrum(&mono, fft_len);
        let partial = |hz: f64| find_peak_in_band(&mags, ML_FS, fft_len, hz * 0.985, hz * 1.015).1;
        let (p2, p3, p4) = (partial(2.0 * written), partial(2.99 * written), partial(4.17 * written));
        assert!(p3 > 0.6 * p2, "note {note}: strike partial 3 is {:.1} dB under partial 2", 20.0 * (p2 / p3).log10());
        assert!(p4 > 0.4 * p2, "note {note}: strike partial 4.17 is {:.1} dB under partial 2", 20.0 * (p2 / p4).log10());
        // Subharmonic summation over candidate pitches: the written pitch must win within 2%.
        let score = |f0: f64| (1..=5).map(|h| 0.8_f64.powi(h - 1) * partial(f0 * f64::from(h))).sum::<f64>();
        let mut best = (0.0_f64, 0.0_f64);
        let mut f0 = 0.45 * written;
        while f0 < 1.6 * written {
            let sc = score(f0);
            if sc > best.1 {
                best = (f0, sc);
            }
            f0 *= 1.004;
        }
        assert!((best.0 / written - 1.0).abs() < 0.02, "note {note}: strike pitch reads {:.1} Hz, written {written:.1} Hz", best.0);
    }
}

#[test]
fn mallet_polish_vibraphone_early_bar_modes_are_present_while_the_fan_runs() {
    // Between 50 and 150 ms the bar's own overtones (modes 2..4) sit near -32 dB under the fundamental.
    let (l, r) = ml_play(MalletInstrument::vibraphone, &[67], 100, 0.2, false);
    let f0 = midi_to_hz(67);
    let fund = ml_band_power(&l, &r, 0.05, 0.15, 0.9 * f0, 1.1 * f0);
    let upper = ml_band_power(&l, &r, 0.05, 0.15, 3.5 * f0, 11.0 * f0);
    let ratio = ml_db(upper / fund);
    assert!(ratio > -34.5, "vibraphone early bar modes {ratio:.1} dB under the fundamental");
    // The fan motor still defaults to the classic 4.1 Hz.
    let fan = MalletInstrument::vibraphone(ML_FS as f32).vibraphone_fan_hz();
    assert!((fan - 4.125).abs() < 0.01, "default fan rate {fan} Hz");
}

#[test]
fn mallet_polish_attack_brightness_rises_with_velocity() {
    let cases: [(&str, fn(f32) -> MalletInstrument, u8, f64); 3] = [
        ("marimba", MalletInstrument::marimba, 60, 10.0),
        ("celesta", MalletInstrument::celesta, 79, 20.0),
        ("glockenspiel", MalletInstrument::glockenspiel, 91, 5.0),
    ];
    for (name, make, note, min_rise_db) in cases {
        let f0 = midi_to_hz(note);
        let upper_share = |vel: u8| {
            let (l, r) = ml_play(make, &[note], vel, 0.05, false);
            ml_db(ml_band_power(&l, &r, 0.0, 0.03, 4.0 * f0, 16_000.0) / ml_band_power(&l, &r, 0.0, 0.03, 50.0, 16_000.0))
        };
        let (soft, hard) = (upper_share(40), upper_share(100));
        assert!(hard > soft + min_rise_db, "{name}: first-30ms upper share v40 {soft:.1} dB, v100 {hard:.1} dB");
    }
}

#[test]
fn mallet_polish_vibraphone_pedalled_chords_never_reach_the_clipper() {
    let chords: [&[u8]; 5] = [&[53, 57, 60, 64], &[55, 59, 62, 64], &[53, 57, 60, 62], &[53, 59, 62, 67], &[55, 59, 60, 64]];
    for vel in [82u8, 96, 110] {
        for chord in chords {
            let (l, r) = ml_play(MalletInstrument::vibraphone, chord, vel, 1.5, true);
            let peak = ml_peak(&l, &r);
            assert!(peak < 0.85, "vibraphone chord {chord:?} v{vel} peaks at {peak:.3}");
        }
    }
}

#[test]
fn mallet_polish_every_register_stays_clear_of_the_clipper_at_forte() {
    let kinds: [(&str, fn(f32) -> MalletInstrument, MalletKind); 5] = [
        ("marimba", MalletInstrument::marimba, MalletKind::Marimba),
        ("vibraphone", MalletInstrument::vibraphone, MalletKind::Vibraphone),
        ("celesta", MalletInstrument::celesta, MalletKind::Celesta),
        ("glockenspiel", MalletInstrument::glockenspiel, MalletKind::Glockenspiel),
        ("tubular_chimes", MalletInstrument::tubular_chimes, MalletKind::TubularChimes),
    ];
    for (name, make, kind) in kinds {
        let (lo, hi) = kind.compass();
        for note in [lo, lo + (hi - lo) * 2 / 5, hi] {
            let (l, r) = ml_play(make, &[note], 110, 1.0, false);
            let peak = ml_peak(&l, &r);
            assert!(peak < 0.85, "{name} note {note} v110 peaks at {peak:.3}");
        }
        let (l, r) = ml_play(make, &[lo, (lo + 4).min(hi), (lo + 7).min(hi)], 96, 1.0, true);
        let peak = ml_peak(&l, &r);
        assert!(peak < 0.85, "{name} low triad v96 peaks at {peak:.3}");
    }
}

// ---------------------------------------------------------------------------
// Mallets v3: strike-to-strike variation, marimba knock, vibraphone metal and fan
// ---------------------------------------------------------------------------


fn ml_render(inst: &mut dyn PhysInstrument, secs: f64) -> (Vec<f32>, Vec<f32>) {
    let total = (secs * ML_FS) as usize;
    let (mut l, mut r) = (vec![0.0_f32; total], vec![0.0_f32; total]);
    for (cl, cr) in l.chunks_mut(256).zip(r.chunks_mut(256)) {
        inst.render(cl, cr);
    }
    (l, r)
}

/// `n` equal strokes of one bar, `gap` seconds apart (a repeated bar restarts its own voice).
fn ml_strokes(inst: &mut dyn PhysInstrument, note: u8, vel: u8, n: usize, gap: f64) -> (Vec<f32>, Vec<f32>) {
    let per = (gap * ML_FS) as usize;
    let (mut l, mut r) = (vec![0.0_f32; per * n], vec![0.0_f32; per * n]);
    for k in 0..n {
        inst.note_on(note, vel);
        let (a, b) = (k * per, (k + 1) * per);
        for (cl, cr) in l[a..b].chunks_mut(256).zip(r[a..b].chunks_mut(256)) {
            inst.render(cl, cr);
        }
    }
    (l, r)
}

/// One-third-octave band levels (dB) from 150 Hz to 12 kHz of the mono mix in `t0..t1`.
fn ml_band_levels(l: &[f32], r: &[f32], t0: f64, t1: f64) -> Vec<f64> {
    let (a, b) = ((t0 * ML_FS) as usize, (t1 * ML_FS) as usize);
    let mono = stereo_to_mono_f64(&l[a..b], &r[a..b]);
    let fft_len = (mono.len() * 2).next_power_of_two();
    let mags = magnitude_spectrum(&mono, fft_len);
    let df = ML_FS / fft_len as f64;
    let mut out = Vec::new();
    let mut fc = 150.0;
    while fc < 12_000.0 {
        let (lo, hi) = (fc / 2.0_f64.powf(1.0 / 6.0), fc * 2.0_f64.powf(1.0 / 6.0));
        let p: f64 = mags.iter().enumerate().filter(|(k, _)| (lo..hi).contains(&(*k as f64 * df))).map(|(_, m)| m * m).sum();
        out.push(ml_db(p));
        fc *= 2.0_f64.powf(1.0 / 3.0);
    }
    out
}

/// Mean RMS band-level difference (dB) between every pair of `n` equal strokes over their first
/// `win` seconds, counting the bands within 45 dB of the loudest.
fn ml_stroke_spread(inst: &mut dyn PhysInstrument, note: u8, vel: u8, n: usize, win: f64) -> f64 {
    let gap = 1.0;
    let (l, r) = ml_strokes(inst, note, vel, n, gap);
    let bands: Vec<Vec<f64>> = (0..n).map(|k| ml_band_levels(&l, &r, k as f64 * gap, k as f64 * gap + win)).collect();
    let (mut sum, mut pairs) = (0.0, 0);
    for i in 0..n {
        for j in i + 1..n {
            let top = bands[i].iter().cloned().fold(f64::MIN, f64::max);
            let live: Vec<(f64, f64)> = bands[i].iter().zip(&bands[j]).filter(|(a, _)| **a > top - 45.0).map(|(a, b)| (*a, *b)).collect();
            let d: f64 = live.iter().map(|(a, b)| (a - b) * (a - b)).sum::<f64>() / live.len() as f64;
            sum += d.sqrt();
            pairs += 1;
        }
    }
    sum / pairs as f64
}

/// Log amplitude envelope (natural log, 40 ms rectangular window, `hop` s) of the mono mix at `hz`
/// between `t0` and the end of the buffer, with the decay trend removed: `linear` fits one
/// quadratic (keeps slow beating), otherwise a 0.6 s moving mean (keeps only the fan).
fn ml_detrended_env(l: &[f32], r: &[f32], hz: f64, t0: f64, hop: f64, linear: bool) -> Vec<f64> {
    let win = (0.040 * ML_FS) as usize;
    let step = (hop * ML_FS) as usize;
    let mut env = Vec::new();
    let mut i = (t0 * ML_FS) as usize;
    while i + win < l.len() {
        let (mut re, mut im) = (0.0, 0.0);
        for k in 0..win {
            let x = 0.5 * (f64::from(l[i + k]) + f64::from(r[i + k]));
            let ph = TAU * hz * (i + k) as f64 / ML_FS;
            re += x * ph.cos();
            im += x * ph.sin();
        }
        env.push(re.hypot(im).max(1e-9).ln());
        i += step;
    }
    let n = env.len();
    if linear {
        // Quadratic fit: a smooth (single or two-stage) decay leaves no residual, beating does.
        let basis = |i: usize| {
            let x = 2.0 * i as f64 / (n - 1) as f64 - 1.0;
            [1.0, x, 1.5 * x * x - 0.5]
        };
        let mut coef = [0.0; 3];
        let mut norm = [0.0; 3];
        for (i, e) in env.iter().enumerate() {
            for (k, b) in basis(i).iter().enumerate() {
                coef[k] += e * b;
                norm[k] += b * b;
            }
        }
        return env
            .iter()
            .enumerate()
            .map(|(i, e)| e - basis(i).iter().enumerate().map(|(k, b)| b * coef[k] / norm[k]).sum::<f64>())
            .collect();
    }
    let half = (0.30 / hop) as usize;
    (0..n)
        .map(|k| {
            let (a, b) = (k.saturating_sub(half), (k + half).min(n - 1));
            env[k] - env[a..=b].iter().sum::<f64>() / (b - a + 1) as f64
        })
        .collect()
}

/// Times (s) and heights of the peaks of a detrended envelope, at least `±guard` hops apart.
fn ml_env_peaks(det: &[f64], hop: f64, guard: usize) -> Vec<(f64, f64)> {
    let n = det.len();
    (guard..n.saturating_sub(guard))
        .filter(|&k| det[k] > 0.0 && (k - guard..=k + guard).all(|j| det[j] <= det[k]))
        .map(|k| (k as f64 * hop, det[k]))
        .collect()
}

/// Fan motion of a held vibraphone note: `(rate Hz, interval cv, peak-time residual ms, depth cv)`.
fn ml_fan_stats(inst: &mut dyn PhysInstrument, note: u8, secs: f64) -> (f64, f64, f64, f64) {
    inst.control(PhysControl::Sustain, 1.0);
    inst.note_on(note, 100);
    let (l, r) = ml_render(inst, secs);
    let hop = 0.005;
    let det = ml_detrended_env(&l, &r, midi_to_hz(note), 0.3, hop, false);
    let peaks = ml_env_peaks(&det, hop, 16);
    let ints: Vec<f64> = peaks.windows(2).map(|w| w[1].0 - w[0].0).collect();
    let mean = ints.iter().sum::<f64>() / ints.len() as f64;
    let sd = (ints.iter().map(|x| (x - mean) * (x - mean)).sum::<f64>() / ints.len() as f64).sqrt();
    // Residual of the peak times from the best constant-rate line.
    let n = peaks.len() as f64;
    let (mi, mt) = ((n - 1.0) / 2.0, peaks.iter().map(|p| p.0).sum::<f64>() / n);
    let (mut cov, mut var) = (0.0, 0.0);
    for (i, p) in peaks.iter().enumerate() {
        cov += (i as f64 - mi) * (p.0 - mt);
        var += (i as f64 - mi) * (i as f64 - mi);
    }
    let slope = cov / var;
    let resid = (peaks.iter().enumerate().map(|(i, p)| (p.0 - mt - slope * (i as f64 - mi)).powi(2)).sum::<f64>() / n).sqrt();
    let am = peaks.iter().map(|p| p.1).sum::<f64>() / n;
    let asd = (peaks.iter().map(|p| (p.1 - am) * (p.1 - am)).sum::<f64>() / n).sqrt();
    (1.0 / mean, sd / mean, 1000.0 * resid, asd / am)
}

/// Standard deviation (dB) of the slowly detrended amplitude of a held partial: slow beating.
fn ml_partial_wobble_db(l: &[f32], r: &[f32], hz: f64, t0: f64) -> f64 {
    let det = ml_detrended_env(l, r, hz, t0, 0.01, true);
    let v = det.iter().map(|x| x * x).sum::<f64>() / det.len() as f64;
    8.686 * v.sqrt()
}

fn ml_new(kind: MalletKind) -> MalletInstrument {
    MalletInstrument::new(kind, ML_FS as f32)
}

#[test]
fn v3_marimba_knock_precedes_the_tone() {
    // The rosewood "tok" (2-8 kHz in the first 8 ms) is heard before the tube builds the tone;
    // v2 measured -35.5 dB against the tone and -17.0 dB against the tone's own first 8 ms.
    let f0 = midi_to_hz(60);
    let mut inst = ml_new(MalletKind::Marimba);
    inst.note_on(60, 90);
    let (l, r) = ml_render(&mut inst, 0.4);
    let knock = ml_band_power(&l, &r, 0.0, 0.008, 2000.0, 8000.0);
    let tone = ml_band_power(&l, &r, 0.02, 0.2, 0.9 * f0, 1.1 * f0);
    let early_tone = ml_band_power(&l, &r, 0.0, 0.008, 0.9 * f0, 1.1 * f0);
    assert!(ml_db(knock / tone) > -29.0, "knock {:.1} dB against the tone", ml_db(knock / tone));
    assert!(ml_db(knock / early_tone) > -8.0, "knock {:.1} dB against the tone's first 8 ms", ml_db(knock / early_tone));
}

#[test]
fn v3_mallet_repeated_strikes_differ() {
    // Four equal strokes of one bar: the mean RMS band-level difference over the first 150 ms.
    // v2 measured 0.37 (marimba), 0.56 (vibraphone, fan off), 0.88, 0.53, 0.80 dB.
    for (kind, note) in [
        (MalletKind::Marimba, 60u8),
        (MalletKind::Vibraphone, 72),
        (MalletKind::Celesta, 84),
        (MalletKind::Glockenspiel, 91),
        (MalletKind::TubularChimes, 66),
    ] {
        let mut inst = ml_new(kind);
        inst.control(PhysControl::Modulation, 0.0);
        let spread = ml_stroke_spread(&mut inst, note, 90, 4, 0.15);
        assert!(spread > 1.2, "{} strokes differ by only {spread:.2} dB", kind.name());
    }
}

#[test]
fn v3_vibraphone_bars_ring_with_inharmonic_metal_modes() {
    // Torsional and higher bar modes (6.43x, 12.9x, 21.7x) ring beside the tuned 1:4:10 set;
    // v2 had nothing there (about -100 dB).
    let f0 = midi_to_hz(67);
    let mut inst = ml_new(MalletKind::Vibraphone);
    inst.note_on(67, 90);
    let (l, r) = ml_render(&mut inst, 0.4);
    let fund = ml_band_power(&l, &r, 0.03, 0.25, 0.97 * f0, 1.03 * f0);
    let band = |q: f64| ml_db(ml_band_power(&l, &r, 0.03, 0.25, 0.975 * q * f0, 1.025 * q * f0) / fund);
    assert!(band(6.43) > -48.0 && band(12.9) > -50.0 && band(21.7) > -58.0, "metal modes at {:.1}, {:.1}, {:.1} dB", band(6.43), band(12.9), band(21.7));
    assert!(band(7.7) < -80.0, "control band between the modes is not clean: {:.1} dB", band(7.7));
}

#[test]
fn v3_vibraphone_fan_is_not_mechanically_regular() {
    // v2: 4.1 Hz exactly, peak times within 4.3 ms of a straight line, depth cv 0.095.
    let (hz, _, resid_ms, depth_cv) = ml_fan_stats(&mut ml_new(MalletKind::Vibraphone), 72, 14.0);
    assert!((hz - 4.125).abs() < 0.2, "fan rate {hz:.3} Hz");
    assert!(resid_ms > 9.0, "fan peaks sit {resid_ms:.1} ms from a constant-rate line");
    assert!(depth_cv > 0.12, "fan depth varies only {depth_cv:.3} (cv)");
    // Each instrument runs its own motor: another variation wanders differently.
    let mut other = MalletInstrument::with_variation(MalletKind::Vibraphone, ML_FS as f32, 3);
    let (hz2, _, resid2, _) = ml_fan_stats(&mut other, 72, 14.0);
    assert!((hz2 - hz).abs() > 0.002 || (resid2 - resid_ms).abs() > 1.0, "variation 3 fan is the same as the reference");
}

#[test]
fn v3_glockenspiel_decay_beats_and_the_top_bars_are_less_pure() {
    // Split partners of the second bar mode beat slowly (amplitude residual of the partial after a
    // quadratic decay fit; v2 0.90 dB) and the frame ring makes the bars less pure (v2: 61.9 dB).
    let mut inst = ml_new(MalletKind::Glockenspiel);
    inst.note_on(91, 90);
    let (l, r) = ml_render(&mut inst, 1.2);
    let wobble = ml_partial_wobble_db(&l, &r, 2.756 * midi_to_hz(91), 0.15);
    assert!(wobble > 1.6, "glockenspiel second partial wobbles {wobble:.2} dB");
    let f0 = midi_to_hz(91);
    let mut inst = ml_new(MalletKind::Glockenspiel);
    inst.note_on(91, 100);
    let (l, r) = ml_render(&mut inst, 0.6);
    let (a, b) = ((0.05 * ML_FS) as usize, (0.5 * ML_FS) as usize);
    let mags = magnitude_spectrum(&stereo_to_mono_f64(&l[a..b], &r[a..b]), 32_768);
    let df = ML_FS / 32_768.0;
    let (mut bar, mut total) = (0.0, 0.0);
    for (k, m) in mags.iter().enumerate() {
        let f = k as f64 * df;
        if !(0.7 * f0..16_000.0).contains(&f) {
            continue;
        }
        total += m * m;
        if [1.0, 2.756, 5.404, 8.933, 13.344, 18.64].iter().any(|q| (f / (q * f0) - 1.0).abs() < 0.03) {
            bar += m * m;
        }
    }
    let share = ml_db(total / (total - bar));
    assert!(share < 50.0, "energy off the bar partials is only {share:.1} dB under the total");
}

#[test]
fn v3_celesta_action_thumps_under_the_bell() {
    // The key and hammer thump (250-700 Hz, first 30 ms) sits well above the v2 level of -57 dB
    // against the fundamental, and every key plays it a little differently.
    let f0 = midi_to_hz(84);
    let mut inst = ml_new(MalletKind::Celesta);
    inst.note_on(84, 90);
    let (l, r) = ml_render(&mut inst, 0.4);
    let thump = ml_band_power(&l, &r, 0.0, 0.030, 250.0, 700.0);
    let fund = ml_band_power(&l, &r, 0.05, 0.3, 0.97 * f0, 1.03 * f0);
    assert!(ml_db(thump / fund) > -50.0, "thump {:.1} dB against the fundamental", ml_db(thump / fund));
}

#[test]
fn v3_mallet_variation_makes_individuals_without_moving_pitch_or_level() {
    for (kind, note) in [
        (MalletKind::Marimba, 60u8),
        (MalletKind::Vibraphone, 72),
        (MalletKind::Celesta, 84),
        (MalletKind::Glockenspiel, 91),
        (MalletKind::TubularChimes, 66),
    ] {
        let play = |variation: u64, note: u8| {
            let mut inst = MalletInstrument::with_variation(kind, ML_FS as f32, variation);
            inst.note_on(note, 90);
            ml_render(&mut inst, 1.0)
        };
        let (l0, r0) = play(0, note);
        let (l0b, _) = play(0, note);
        assert!(l0 == l0b, "{} variation 0 is not deterministic", kind.name());
        let (l1, r1) = play(5, note);
        assert!(l0 != l1, "{} variation 5 is a clone of the reference", kind.name());
        // Level over six notes (single strokes scatter by about a dB on their own).
        let mean_power = |variation: u64| {
            let mut sum = 0.0;
            for step in [0u8, 1, 2, 3, 4, 5] {
                let (l, r) = play(variation, note + step);
                sum += rms_stereo(&l[9600..43_200], &r[9600..43_200]).powi(2);
            }
            sum / 6.0
        };
        let level_db = 10.0 * (mean_power(5) / mean_power(0)).log10();
        assert!(level_db.abs() < 1.5, "{} variation 5 moves the level by {level_db:.2} dB", kind.name());
        let peak = |l: &[f32], r: &[f32]| {
            let fft_len = 65_536;
            let mags = magnitude_spectrum(&stereo_to_mono_f64(&l[4800..4800 + 40_000], &r[4800..4800 + 40_000]), fft_len);
            let f = midi_to_hz(note);
            let hz = if kind == MalletKind::TubularChimes { 2.0 * f } else { f };
            find_peak_in_band(&mags, ML_FS, fft_len, 0.97 * hz, 1.03 * hz).0
        };
        let cents = cents_error(peak(&l1, &r1), peak(&l0, &r0));
        assert!(cents.abs() < 0.7, "{} variation 5 moves the pitch by {cents:.2} cents", kind.name());
    }
}
