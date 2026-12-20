//! Quantitative acoustic convergence & real-time safety test suite for `GrandPiano`.
//!
//! Verifies Gates G1–G7 and G10 from `physical-instruments-math-spec.md`:
//! - G1: Pitch accuracy (all 88 keys within +/- 2.0 cents of analytic Railsback)
//!       & stiff-string partials 1..=12 within +/- 3.0 cents RMS.
//! - G2: Sample-rate invariance across 44.1 / 48 / 96 kHz (pitch <= 0.5 cents,
//!       1/3-octave band levels <= 1.2 dB, T60 within +/- 8%).
//! - G3: Strict passivity & zero blow-up (10 s all-88-keys pedal-down fortissimo,
//!       0 NaN/Inf, 0 subnormals, peak <= 1.0 FS, >= 40 dB decay after release).
//! - G4: Velocity-to-loudness & brightness monotonicity across [20, 45, 70, 95, 120],
//!       dynamic span 30–42 dB, adjacent-key mezzo RMS step <= 2.5 dB across all 88 keys.
//! - G5: Two-stage decay & living unison beating on C3, C4, A4, C5
//!       (early/late slope > 1.4x, late T60 in [4, 45] s, beating deviation in [0.5, 5.0] dB).
//! - G6: Sympathetic harmonic selectivity (>= +12 dB C4 vs C#4 when C3 struck)
//!       & sustain pedal bloom (+1.5..+4.5 dB over 1–3 s).
//! - G7: Alias-free longitudinal phantoms & nonlinearity check on forte A0/C2
//!       (>= 35 dB inter-partial gap suppression across 4–12 kHz, 48k vs 96k).
//! - G10: Counting `GlobalAlloc` exact 0 allocations/deallocations on RT paths &
//!        bit-identical chunk-size determinism across [1, 17, 64, 256, 512].

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::f64::consts::TAU;
use std::time::Instant;

use makepad_phys_dsp::dispersion::stiff_partial_freq;
use makepad_phys_instruments::piano::{
    inharmonicity_b, railsback_freq_hz, GrandPiano, PianoConfig, PianoPreset, StereoPerspective,
    PIANO_MAX_NOTE, PIANO_MIN_NOTE, PIANO_NUM_KEYS,
};
use makepad_phys_instruments::{PhysControl, PhysInstrument};

// ---------------------------------------------------------------------------
// Thread-local counting GlobalAlloc for Gate G10 (RT zero-alloc proof)
// ---------------------------------------------------------------------------

struct CountingAlloc;

thread_local! {
    static COUNTING_ENABLED: Cell<bool> = const { Cell::new(false) };
    static ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
    static DEALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Delegates directly to `std::alloc::System` without modifying layouts or pointers.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNTING_ENABLED.with(|en| {
            if en.get() {
                ALLOC_COUNT.with(|c| c.set(c.get().saturating_add(1)));
            }
        });
        // SAFETY: Forwarded unchanged to System allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        COUNTING_ENABLED.with(|en| {
            if en.get() {
                DEALLOC_COUNT.with(|c| c.set(c.get().saturating_add(1)));
            }
        });
        // SAFETY: Forwarded unchanged to System allocator.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn count_rt_allocs<F: FnOnce()>(f: F) -> (usize, usize) {
    ALLOC_COUNT.with(|c| c.set(0));
    DEALLOC_COUNT.with(|c| c.set(0));
    COUNTING_ENABLED.with(|en| en.set(true));
    f();
    COUNTING_ENABLED.with(|en| en.set(false));
    let a = ALLOC_COUNT.with(|c| c.get());
    let d = DEALLOC_COUNT.with(|c| c.get());
    (a, d)
}

// ---------------------------------------------------------------------------
// Pure-Rust spectral analysis helpers (zero external deps)
// ---------------------------------------------------------------------------

fn render_stereo(inst: &mut GrandPiano, frames: usize) -> (Vec<f32>, Vec<f32>) {
    let mut l = vec![0.0_f32; frames];
    let mut r = vec![0.0_f32; frames];
    inst.render(&mut l, &mut r);
    (l, r)
}

fn stereo_rms(l: &[f32], r: &[f32]) -> f64 {
    let n = l.len().min(r.len());
    if n == 0 {
        return 0.0;
    }
    let mut sum = 0.0_f64;
    for i in 0..n {
        let lv = f64::from(l[i]);
        let rv = f64::from(r[i]);
        sum += 0.5 * (lv * lv + rv * rv);
    }
    (sum / (n as f64)).sqrt()
}

fn mono_sum(l: &[f32], r: &[f32]) -> Vec<f64> {
    l.iter()
        .zip(r.iter())
        .map(|(&a, &b)| 0.5 * (f64::from(a) + f64::from(b)))
        .collect()
}

/// 4-term Blackman-Harris window (`-92 dB` sidelobes to prevent stronger upper partials from
/// pulling weak bass fundamentals on dipole-radiated piano notes).
#[inline]
fn blackman_harris(i: usize, n: usize) -> f64 {
    let t = TAU * (i as f64) / ((n.saturating_sub(1)).max(1) as f64);
    0.35875 - 0.48829 * t.cos() + 0.14128 * (2.0 * t).cos() - 0.01168 * (3.0 * t).cos()
}

/// Evaluate exact Hann-windowed DTFT magnitude at frequency `freq_hz` (narrow main lobe to
/// minimize resonant filter slope pulling).
fn dtft_mag_hann(samples: &[f64], fs: f64, freq_hz: f64) -> f64 {
    let n = samples.len();
    if n < 4 {
        return 0.0;
    }
    let w = TAU * freq_hz / fs;
    let cw = w.cos();
    let sw = w.sin();

    let mut cos_k = 1.0_f64;
    let mut sin_k = 0.0_f64;
    let mut re = 0.0_f64;
    let mut im = 0.0_f64;

    let hw = TAU / ((n - 1) as f64);
    let hcw = hw.cos();
    let hsw = hw.sin();
    let mut h_cos = 1.0_f64;
    let mut h_sin = 0.0_f64;

    for &x in samples {
        let win = 0.5 * (1.0 - h_cos);
        let xw = x * win;
        re += xw * cos_k;
        im -= xw * sin_k;

        let nc = cos_k * cw - sin_k * sw;
        let ns = sin_k * cw + cos_k * sw;
        cos_k = nc;
        sin_k = ns;

        let nhc = h_cos * hcw - h_sin * hsw;
        let nhs = h_sin * hcw + h_cos * hsw;
        h_cos = nhc;
        h_sin = nhs;
    }
    (re * re + im * im).sqrt() / (0.5 * n as f64)
}

/// Locate the exact spectral peak frequency near `target_hz` within `+/- rel_span`
/// using 1 radix-2 FFT bracket + 10 golden-section DTFT refinements (`< 0.01 cents` accuracy).
fn find_peak_freq_near(samples: &[f64], fs: f64, target_hz: f64, rel_span: f64) -> (f64, f64) {
    let f_lo = (target_hz * (1.0 - rel_span)).max(15.0);
    let f_hi = (target_hz * (1.0 + rel_span)).min(0.47 * fs);
    let fft_len = (samples.len() * 2).next_power_of_two().clamp(2048, 65536);
    let pwr = power_spectrum(samples, fs, fft_len);
    let bin_hz = fs / (fft_len as f64);

    let k_lo = ((f_lo / bin_hz).floor() as usize).max(1);
    let k_hi = ((f_hi / bin_hz).ceil() as usize).min(pwr.len() - 1);

    let mut best_k = k_lo;
    let mut best_p = -1.0_f64;
    for k in k_lo..=k_hi {
        if pwr[k] > best_p {
            best_p = pwr[k];
            best_k = k;
        }
    }

    let best_f = (best_k as f64) * bin_hz;
    let mut a = (best_f - bin_hz).max(f_lo);
    let mut b = (best_f + bin_hz).min(f_hi);
    const INV_PHI: f64 = 0.618_033_988_749_894_9;
    let mut c = b - INV_PHI * (b - a);
    let mut d = a + INV_PHI * (b - a);
    let mut fc = dtft_mag_hann(samples, fs, c);
    let mut fd = dtft_mag_hann(samples, fs, d);
    for _ in 0..10 {
        if fc > fd {
            b = d;
            d = c;
            fd = fc;
            c = b - INV_PHI * (b - a);
            fc = dtft_mag_hann(samples, fs, c);
        } else {
            a = c;
            c = d;
            fc = fd;
            d = a + INV_PHI * (b - a);
            fd = dtft_mag_hann(samples, fs, d);
        }
    }
    let f_peak = 0.5 * (a + b);
    let m_peak = dtft_mag_hann(samples, fs, f_peak);
    (f_peak, m_peak)
}

/// In-place iterative radix-2 Cooley-Tukey FFT (`re.len() == im.len() == 2^k`).
fn fft_radix2(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);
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
        let ang = -TAU / (len as f64);
        let wlen_re = ang.cos();
        let wlen_im = ang.sin();
        let half = len >> 1;
        let mut i = 0usize;
        while i < n {
            let mut w_re = 1.0_f64;
            let mut w_im = 0.0_f64;
            for k in 0..half {
                let u_re = re[i + k];
                let u_im = im[i + k];
                let v_re = re[i + k + half] * w_re - im[i + k + half] * w_im;
                let v_im = re[i + k + half] * w_im + im[i + k + half] * w_re;
                re[i + k] = u_re + v_re;
                im[i + k] = u_im + v_im;
                re[i + k + half] = u_re - v_re;
                im[i + k + half] = u_im - v_im;
                let nw_re = w_re * wlen_re - w_im * wlen_im;
                let nw_im = w_re * wlen_im + w_im * wlen_re;
                w_re = nw_re;
                w_im = nw_im;
            }
            i += len;
        }
        len <<= 1;
    }
}

/// Compute Blackman-Harris-windowed Parseval-normalized power spectrum of `samples` padded to
/// `fft_len` (summing bins over any frequency band gives exact RMS^2 independent of `N` and `fft_len`).
fn power_spectrum(samples: &[f64], fs: f64, fft_len: usize) -> Vec<f64> {
    let n = samples.len().min(fft_len);
    let mut re = vec![0.0_f64; fft_len];
    let mut im = vec![0.0_f64; fft_len];
    let mut win_sq_sum = 0.0;
    for i in 0..n {
        let w = blackman_harris(i, n);
        re[i] = samples[i] * w;
        win_sq_sum += w * w;
    }
    fft_radix2(&mut re, &mut im);
    // Exact Parseval one-sided power density normalization: sum_{k=1..N/2} pwr[k] ~= mean(x^2)
    let norm2 = 2.0 / ((fft_len as f64) * win_sq_sum.max(1.0));
    let _ = fs;
    (0..=fft_len / 2)
        .map(|k| (re[k] * re[k] + im[k] * im[k]) * norm2)
        .collect()
}

fn spectral_centroid_hz(samples: &[f64], fs: f64) -> f64 {
    let fft_len = samples.len().next_power_of_two().clamp(2048, 32768);
    let pwr = power_spectrum(samples, fs, fft_len);
    let bin_hz = fs / (fft_len as f64);
    let mut num = 0.0;
    let mut den = 0.0;
    for (k, &p) in pwr.iter().enumerate().skip(1) {
        let f = (k as f64) * bin_hz;
        if f > 18_000.0 {
            break;
        }
        let mag = p.sqrt();
        num += f * mag;
        den += mag;
    }
    if den > 1e-20 {
        num / den
    } else {
        0.0
    }
}

fn cents_error(measured: f64, target: f64) -> f64 {
    1200.0 * (measured / target).log2()
}

fn linear_regression_slope(xs: &[f64], ys: &[f64]) -> (f64, f64) {
    let n = xs.len().min(ys.len()) as f64;
    if n < 2.0 {
        return (0.0, 0.0);
    }
    let mx = xs.iter().sum::<f64>() / n;
    let my = ys.iter().sum::<f64>() / n;
    let mut num = 0.0;
    let mut den = 0.0;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        let dx = x - mx;
        num += dx * (y - my);
        den += dx * dx;
    }
    let slope = if den > 1e-18 { num / den } else { 0.0 };
    let intercept = my - slope * mx;
    (slope, intercept)
}

// ---------------------------------------------------------------------------
// Gate G1 + G4 (88-key compass): Pitch accuracy, Railsback, partials 1..12,
// adjacent-key mezzo RMS smoothness, and construction speed
// ---------------------------------------------------------------------------

#[test]
fn gate_g1_and_g4_all_88_keys_pitch_inharmonicity_and_evenness() {
    let fs = 48_000.0_f64;
    let t0 = Instant::now();
    let mut piano = GrandPiano::new(fs as f32);
    let build_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let mut worst_f1_cents = 0.0_f64;
    let mut worst_f1_midi = 21u8;
    let mut mezzo_rms_db = [0.0_f64; PIANO_NUM_KEYS];

    // Check Railsback stretch shape sanity (A4 exact, bass flat, treble sharp)
    let f_a4 = railsback_freq_hz(69, PianoPreset::ConcertGrand, 440.0);
    assert!((f_a4 - 440.0).abs() < 1e-9);
    let c_a0 = cents_error(railsback_freq_hz(21, PianoPreset::ConcertGrand, 440.0), 27.5);
    let c_c8 = cents_error(
        railsback_freq_hz(108, PianoPreset::ConcertGrand, 440.0),
        4186.009044809578,
    );
    assert!(
        (-24.0..=-8.0).contains(&c_a0),
        "A0 Railsback stretch out of concert-grand range: {:.2} cents",
        c_a0
    );
    assert!(
        (20.0..=42.0).contains(&c_c8),
        "C8 Railsback stretch out of concert-grand range: {:.2} cents",
        c_c8
    );

    // Check U-shaped inharmonicity B(k)
    let b_a0 = inharmonicity_b(21, PianoPreset::ConcertGrand, 440.0);
    let b_e2 = inharmonicity_b(40, PianoPreset::ConcertGrand, 440.0);
    let b_c4 = inharmonicity_b(60, PianoPreset::ConcertGrand, 440.0);
    let b_c8 = inharmonicity_b(108, PianoPreset::ConcertGrand, 440.0);
    assert!(
        b_e2 < b_a0 && b_e2 < b_c4 && b_c4 < b_c8,
        "B(k) not U-shaped: A0={:.2e}, E2={:.2e}, C4={:.2e}, C8={:.2e}",
        b_a0,
        b_e2,
        b_c4,
        b_c8
    );

    // Measure ALL 88 keys: fundamental pitch accuracy (G1) and mezzo RMS (G4)
    for midi in PIANO_MIN_NOTE..=PIANO_MAX_NOTE {
        piano.reset();
        piano.note_on(midi, 80);

        // Spec G1 steady window: clean sustain window across all 88 keys
        let (skip_s, dur_s) = if midi < 36 {
            (0.10, 0.68)
        } else if midi < 60 {
            (0.10, 0.52)
        } else if midi < 85 {
            (0.08, 0.34)
        } else {
            (0.02, 0.18)
        };
        let total_frames = (dur_s * fs) as usize;
        let (l, r) = render_stereo(&mut piano, total_frames);
        let rms = stereo_rms(&l[..(0.18 * fs) as usize], &r[..(0.18 * fs) as usize]);
        assert!(rms > 1e-5, "Key {} produced silent output!", midi);
        mezzo_rms_db[(midi - PIANO_MIN_NOTE) as usize] = 20.0 * rms.log10();

        let mono = mono_sum(&l, &r);
        let skip = (skip_s * fs) as usize;
        let win = &mono[skip..];
        let target_f1 = railsback_freq_hz(midi, PianoPreset::ConcertGrand, 440.0);
        let (meas_f1, peak_mag) = find_peak_freq_near(win, fs, target_f1, 0.045);
        assert!(
            peak_mag > 1e-6,
            "Key {} fundamental peak missing near {:.2} Hz",
            midi,
            target_f1
        );
        let err_cents = cents_error(meas_f1, target_f1).abs();
        if err_cents > worst_f1_cents {
            worst_f1_cents = err_cents;
            worst_f1_midi = midi;
        }
    }
    assert!(
        worst_f1_cents <= 2.0,
        "G1 FAIL worst across 88 keys on MIDI {}: err {:.3} cents > 2.0",
        worst_f1_midi,
        worst_f1_cents
    );

    // G4: adjacent-key mezzo RMS step <= 2.5 dB across all 88 keys
    let mut worst_step_db = 0.0_f64;
    let mut worst_step_pair = (21u8, 22u8);
    for i in 0..(PIANO_NUM_KEYS - 1) {
        let step = (mezzo_rms_db[i + 1] - mezzo_rms_db[i]).abs();
        if step > worst_step_db {
            worst_step_db = step;
            worst_step_pair = (PIANO_MIN_NOTE + i as u8, PIANO_MIN_NOTE + i as u8 + 1);
        }
    }
    assert!(
        worst_step_db <= 2.5,
        "G4 FAIL adjacent-key mezzo step {:.2} dB > 2.5 dB between MIDI {} and {} ({:.2} vs {:.2} dB)",
        worst_step_db,
        worst_step_pair.0,
        worst_step_pair.1,
        mezzo_rms_db[(worst_step_pair.0 - PIANO_MIN_NOTE) as usize],
        mezzo_rms_db[(worst_step_pair.1 - PIANO_MIN_NOTE) as usize]
    );

    // G1: Partials 1..=12 stiff-string inharmonicity tracking within +/- 3.0 cents RMS
    let partial_keys = [21u8, 36, 48, 60, 69, 84, 96, 108];
    let mut worst_partial_rms = 0.0_f64;
    for &midi in &partial_keys {
        piano.reset();
        piano.note_on(midi, 100);
        let dur_s = if midi < 40 { 0.48 } else { 0.28 };
        let (l, r) = render_stereo(&mut piano, (dur_s * fs) as usize);
        let mono = mono_sum(&l, &r);
        let skip = (0.030 * fs) as usize;
        let win = &mono[skip..];

        let spec = *piano.key_spec(midi).unwrap();
        let mut sum_sq = 0.0;
        let mut checked = 0usize;
        for n in 1..=12 {
            let fn_target = stiff_partial_freq(spec.f1_hz, spec.b_inharm, n);
            if fn_target > 0.38 * fs {
                break;
            }
            // Skip partials sitting directly on a hammer strike-point node sin(pi * n * beta) ~= 0
            let node_factor = (std::f64::consts::PI * (n as f64) * spec.strike_beta)
                .sin()
                .abs();
            if n > 1 && node_factor < 0.14 {
                continue;
            }
            let (fn_meas, mag) = find_peak_freq_near(win, fs, fn_target, 0.025);
            if mag < 1e-6 {
                continue;
            }
            let c_err = cents_error(fn_meas, fn_target);
            sum_sq += c_err * c_err;
            checked += 1;
        }
        assert!(checked >= 3, "MIDI {} checked too few partials ({})", midi, checked);
        let rms_cents = (sum_sq / (checked as f64)).sqrt();
        worst_partial_rms = worst_partial_rms.max(rms_cents);
        assert!(
            rms_cents <= 3.0,
            "G1 FAIL partials 1..12 on MIDI {}: RMS {:.3} cents > 3.0 ({} partials)",
            midi,
            rms_cents,
            checked
        );
    }

    println!(
        "[G1/G4] build={:.2}ms | worst_f1={:.3}c (MIDI {}) | worst_partials_rms={:.3}c | worst_adj_step={:.2}dB ({}->{}) | A0={:+.1}c C8={:+.1}c",
        build_ms,
        worst_f1_cents,
        worst_f1_midi,
        worst_partial_rms,
        worst_step_db,
        worst_step_pair.0,
        worst_step_pair.1,
        c_a0,
        c_c8
    );
}

// ---------------------------------------------------------------------------
// Gate G2: Sample-Rate Invariance (44.1 kHz vs 48 kHz vs 96 kHz)
// ---------------------------------------------------------------------------

#[test]
fn gate_g2_sample_rate_invariance_44k1_48k_96k() {
    let rates = [44_100.0_f64, 48_000.0_f64, 96_000.0_f64];
    let test_keys = [36u8, 60, 84]; // C2, C4, C6

    // 1/3-octave center frequencies from 80 Hz to 10 kHz
    let mut band_centers = Vec::new();
    let mut fc = 80.0_f64;
    while fc <= 10_200.0 {
        band_centers.push(fc);
        fc *= 2.0_f64.powf(1.0 / 3.0);
    }

    let mut worst_pitch_delta = 0.0_f64;
    let mut worst_band_delta_db = 0.0_f64;
    let mut worst_t60_pct = 0.0_f64;

    for &midi in &test_keys {
        let mut pitches = [0.0_f64; 3];
        let mut band_dbs: Vec<Vec<f64>> = Vec::with_capacity(3);
        let mut t60s = [0.0_f64; 3];

        for (r_idx, &fs) in rates.iter().enumerate() {
            let mut piano = GrandPiano::new(fs as f32);
            piano.note_on(midi, 90);
            let dur_s = 1.2;
            let (l, r) = render_stereo(&mut piano, (dur_s * fs) as usize);
            let mono = mono_sum(&l, &r);

            // Pitch on 0.05..0.55 s
            let s0 = (0.05 * fs) as usize;
            let s1 = (0.55 * fs) as usize;
            let target_f1 = railsback_freq_hz(midi, PianoPreset::ConcertGrand, 440.0);
            let (f_meas, _) = find_peak_freq_near(&mono[s0..s1], fs, target_f1, 0.03);
            pitches[r_idx] = f_meas;

            // 1/3-octave band levels on 0.02..0.60 s
            let spec_win = &mono[(0.02 * fs) as usize..(0.60 * fs) as usize];
            let fft_len = spec_win.len().next_power_of_two();
            let pwr = power_spectrum(spec_win, fs, fft_len);
            let bin_hz = fs / (fft_len as f64);
            let half_third = 2.0_f64.powf(1.0 / 6.0);
            let mut bands = Vec::with_capacity(band_centers.len());
            for &center in &band_centers {
                let lo = ((center / half_third) / bin_hz).floor().max(1.0) as usize;
                let hi = (((center * half_third) / bin_hz).ceil() as usize).min(pwr.len() - 1);
                let mut sum_p = 0.0;
                for k in lo..=hi {
                    sum_p += pwr[k];
                }
                bands.push(10.0 * sum_p.max(1e-30).log10());
            }
            band_dbs.push(bands);

            // Decay T60 estimate from log-RMS slope over 0.15..1.15 s (100 ms frames)
            let mut ts = Vec::new();
            let mut dbs = Vec::new();
            for step in 0..10 {
                let t_start = 0.15 + 0.10 * (step as f64);
                let i0 = (t_start * fs) as usize;
                let i1 = ((t_start + 0.10) * fs) as usize;
                let rms = stereo_rms(&l[i0..i1], &r[i0..i1]);
                ts.push(t_start + 0.05);
                dbs.push(20.0 * rms.max(1e-12).log10());
            }
            let (slope_db_s, _) = linear_regression_slope(&ts, &dbs);
            t60s[r_idx] = 60.0 / (-slope_db_s).max(0.1);
        }

        // Compare 44.1k and 96k against 48k reference
        let ref_peak_band = band_dbs[1]
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        for other in [0usize, 2usize] {
            let dp = cents_error(pitches[other], pitches[1]).abs();
            worst_pitch_delta = worst_pitch_delta.max(dp);
            assert!(
                dp <= 0.5,
                "G2 FAIL pitch drift MIDI {} ({} vs 48k): {:.3} cents > 0.5",
                midi,
                rates[other],
                dp
            );

            for (b_idx, &_center) in band_centers.iter().enumerate() {
                // Only compare active bands within 30 dB of spectral peak
                if band_dbs[1][b_idx] < ref_peak_band - 30.0 {
                    continue;
                }
                let diff_db = (band_dbs[other][b_idx] - band_dbs[1][b_idx]).abs();
                worst_band_delta_db = worst_band_delta_db.max(diff_db);
            }

            let dt60_pct = 100.0 * (t60s[other] - t60s[1]).abs() / t60s[1].max(0.01);
            worst_t60_pct = worst_t60_pct.max(dt60_pct);
            assert!(
                dt60_pct <= 8.0,
                "G2 FAIL T60 drift MIDI {} ({} vs 48k): {:.2}% > 8% ({:.2}s vs {:.2}s)",
                midi,
                rates[other],
                dt60_pct,
                t60s[other],
                t60s[1]
            );
        }
    }
    println!(
        "[G2] worst_pitch_delta={:.3}c | worst_1/3oct_delta={:.2}dB | worst_t60_drift={:.2}%",
        worst_pitch_delta, worst_band_delta_db, worst_t60_pct
    );
    assert!(
        worst_band_delta_db <= 1.2,
        "G2 FAIL worst 1/3-oct delta {:.2} dB > 1.2 dB",
        worst_band_delta_db
    );
}

// ---------------------------------------------------------------------------
// Gate G3: Strict Passivity & Zero Blow-Up (10 s All-88-Keys Pedal-Down Stress)
// ---------------------------------------------------------------------------

#[test]
fn gate_g3_strict_passivity_10s_all_88_keys_pedal_down() {
    let fs = 48_000.0_f64;
    let mut piano = GrandPiano::new(fs as f32);
    piano.control(PhysControl::Sustain, 1.0);

    let block = 512usize;
    let total_samples = (10.0 * fs) as usize;
    let release_at = (2.5 * fs) as usize;

    let mut l_buf = vec![0.0_f32; block];
    let mut r_buf = vec![0.0_f32; block];

    let mut next_key = PIANO_MIN_NOTE;
    let mut released = false;
    let mut peak_abs = 0.0_f32;
    let mut attack_peak_rms = 0.0_f64;
    let mut sec_energy = [0.0_f64; 10];
    let mut sec_counts = [0usize; 10];
    let mut last_half_sec_e = 0.0_f64;
    let mut last_half_sec_n = 0usize;
    let last_half_start = (9.5 * fs) as usize;

    let mut rendered = 0usize;
    while rendered < total_samples {
        // Strike all 88 keys fortissimo across the first ~0.4 s with pedal down
        if next_key <= PIANO_MAX_NOTE {
            for _ in 0..3 {
                if next_key <= PIANO_MAX_NOTE {
                    piano.note_on(next_key, 127);
                    next_key += 1;
                }
            }
        }
        if !released && rendered >= release_at {
            piano.all_notes_off();
            released = true;
        }

        let n = block.min(total_samples - rendered);
        piano.render(&mut l_buf[..n], &mut r_buf[..n]);

        let mut blk_e = 0.0_f64;
        for i in 0..n {
            let lv = l_buf[i];
            let rv = r_buf[i];
            assert!(
                lv.is_finite() && rv.is_finite(),
                "G3 FAIL non-finite output at sample {}",
                rendered + i
            );
            assert!(
                !lv.is_subnormal() && !rv.is_subnormal(),
                "G3 FAIL subnormal output at sample {}: L={:e} R={:e}",
                rendered + i,
                lv,
                rv
            );
            let a = lv.abs().max(rv.abs());
            assert!(
                a <= 1.0,
                "G3 FAIL output exceeded 1.0 FS ({}) at sample {}",
                a,
                rendered + i
            );
            peak_abs = peak_abs.max(a);

            let e = 0.5 * (f64::from(lv) * f64::from(lv) + f64::from(rv) * f64::from(rv));
            blk_e += e;
            let idx = rendered + i;
            let sec = (idx / (fs as usize)).min(9);
            sec_energy[sec] += e;
            sec_counts[sec] += 1;
            if idx >= last_half_start {
                last_half_sec_e += e;
                last_half_sec_n += 1;
            }
        }
        let blk_rms = (blk_e / (n as f64)).sqrt();
        if rendered < release_at {
            attack_peak_rms = attack_peak_rms.max(blk_rms);
        }
        rendered += n;
    }

    // Strictly monotonic energy decay after release (seconds 3..10)
    let sec_rms: [f64; 10] = std::array::from_fn(|s| {
        if sec_counts[s] > 0 {
            (sec_energy[s] / (sec_counts[s] as f64)).sqrt()
        } else {
            0.0
        }
    });
    for s in 3..9 {
        assert!(
            sec_rms[s + 1] <= sec_rms[s] * 1.001 + 1e-9,
            "G3 FAIL non-monotonic post-release energy: sec {} RMS={:e} -> sec {} RMS={:e}",
            s,
            sec_rms[s],
            s + 1,
            sec_rms[s + 1]
        );
    }

    let final_rms = (last_half_sec_e / (last_half_sec_n as f64)).sqrt();
    let drop_db = 20.0 * (attack_peak_rms / final_rms.max(1e-15)).log10();
    assert!(
        drop_db >= 40.0,
        "G3 FAIL post-release decay {:.1} dB < 40 dB (attack={:.4}, final={:e})",
        drop_db,
        attack_peak_rms,
        final_rms
    );

    println!(
        "[G3] 10s_88keys_pedal peak={:.4} FS | post_release_drop={:.1} dB | 0 NaN | 0 subnormals",
        peak_abs, drop_db
    );
}

// ---------------------------------------------------------------------------
// Gate G4: Velocity-to-Loudness & Brightness Monotonicity + 30-42 dB Span
// ---------------------------------------------------------------------------

#[test]
fn gate_g4_velocity_loudness_centroid_and_dynamic_span() {
    let fs = 48_000.0_f64;
    let mut piano = GrandPiano::new(fs as f32);
    let velocities = [20u8, 45, 70, 95, 120];
    let test_keys = [(36u8, "C2"), (60u8, "C4"), (84u8, "C6")];

    for &(midi, label) in &test_keys {
        let mut rms_list = [0.0_f64; 5];
        let mut cent_list = [0.0_f64; 5];
        for (i, &vel) in velocities.iter().enumerate() {
            piano.reset();
            piano.note_on(midi, vel);
            let (l, r) = render_stereo(&mut piano, (0.40 * fs) as usize);
            rms_list[i] = stereo_rms(&l, &r);
            let mono = mono_sum(&l, &r);
            // Spectral centroid over attack + early sustain (0.005..0.35 s)
            cent_list[i] = spectral_centroid_hz(&mono[(0.005 * fs) as usize..(0.35 * fs) as usize], fs);
        }

        for i in 0..4 {
            assert!(
                rms_list[i + 1] > rms_list[i],
                "G4 FAIL non-monotonic RMS on {}: v{}={:.6} -> v{}={:.6}",
                label,
                velocities[i],
                rms_list[i],
                velocities[i + 1],
                rms_list[i + 1]
            );
            assert!(
                cent_list[i + 1] > cent_list[i],
                "G4 FAIL non-monotonic centroid on {}: v{}={:.1}Hz -> v{}={:.1}Hz",
                label,
                velocities[i],
                cent_list[i],
                velocities[i + 1],
                cent_list[i + 1]
            );
        }

        let span_db = 20.0 * (rms_list[4] / rms_list[0]).log10();
        println!(
            "[G4] {} span={:.2} dB (v20={:.6}, v120={:.6}) | centroids(Hz)=[{:.0}, {:.0}, {:.0}, {:.0}, {:.0}]",
            label, span_db, rms_list[0], rms_list[4], cent_list[0], cent_list[1], cent_list[2], cent_list[3], cent_list[4]
        );
        assert!(
            (30.0..=42.0).contains(&span_db),
            "G4 FAIL dynamic span on {}: {:.2} dB not in [30.0, 42.0] dB",
            label,
            span_db
        );
    }
}

// ---------------------------------------------------------------------------
// Gate G5: Piano Two-Stage Decay & Living Unison Beating (C3, C4, A4, C5)
// ---------------------------------------------------------------------------

#[test]
fn gate_g5_two_stage_decay_and_living_unison_beating() {
    let fs = 48_000.0_f64;
    let mut piano = GrandPiano::new(fs as f32);
    let keys = [(48u8, "C3"), (60u8, "C4"), (69u8, "A4"), (72u8, "C5")];

    for &(midi, label) in &keys {
        piano.reset();
        piano.note_on(midi, 96);
        let (l, r) = render_stereo(&mut piano, (5.0 * fs) as usize);
        let mono = mono_sum(&l, &r);
        let f1 = railsback_freq_hz(midi, PianoPreset::ConcertGrand, 440.0);

        // Extract fundamental envelope via 80 ms Hann-windowed DTFT at f1, stepping 40 ms
        let win_len = (0.080 * fs) as usize;
        let hop = (0.040 * fs) as usize;
        let mut ts = Vec::new();
        let mut dbs = Vec::new();
        let mut pos = (0.030 * fs) as usize;
        while pos + win_len <= mono.len() {
            let t_mid = (pos as f64 + 0.5 * (win_len as f64)) / fs;
            let mag = dtft_mag_hann(&mono[pos..pos + win_len], fs, f1);
            ts.push(t_mid);
            dbs.push(20.0 * mag.max(1e-12).log10());
            pos += hop;
        }

        // Early slope (0.05..0.60 s) vs late slope (1.80..4.50 s)
        let mut early_t = Vec::new();
        let mut early_db = Vec::new();
        let mut late_t = Vec::new();
        let mut late_db = Vec::new();
        for (&t, &db) in ts.iter().zip(dbs.iter()) {
            if (0.05..=0.60).contains(&t) {
                early_t.push(t);
                early_db.push(db);
            } else if (1.80..=4.50).contains(&t) {
                late_t.push(t);
                late_db.push(db);
            }
        }

        let (early_slope, _) = linear_regression_slope(&early_t, &early_db);
        let (late_slope, late_intercept) = linear_regression_slope(&late_t, &late_db);
        let early_rate = -early_slope;
        let late_rate = -late_slope;
        let ratio = early_rate / late_rate.max(1e-6);
        let late_t60 = 60.0 / late_rate.max(1e-6);

        if !(4.0..=45.0).contains(&late_t60) || ratio <= 1.4 {
            // Print coarse 0.3s envelope trace for diagnosis
            let mut trace = String::new();
            for (idx, (&t, &db)) in ts.iter().zip(dbs.iter()).enumerate() {
                if idx % 8 == 0 {
                    trace.push_str(&format!("{:.1}s:{:.1} ", t, db));
                }
            }
            println!(
                "  [G5-diag] {} early={:.2} late={:.2} dB/s trace: {}",
                label, early_rate, late_rate, trace
            );
        }

        assert!(
            ratio > 1.4,
            "G5 FAIL two-stage ratio on {}: early={:.2} dB/s, late={:.2} dB/s, ratio={:.2}x <= 1.4x",
            label,
            early_rate,
            late_rate,
            ratio
        );
        assert!(
            (4.0..=45.0).contains(&late_t60),
            "G5 FAIL late T60 on {}: {:.2} s not in [4, 45] s",
            label,
            late_t60
        );

        // Fundamental envelope RMS deviation from single exponential over 0.6..4.5 s
        let mut beat_t = Vec::new();
        let mut beat_db = Vec::new();
        for (&t, &db) in ts.iter().zip(dbs.iter()) {
            if (0.60..=4.50).contains(&t) {
                beat_t.push(t);
                beat_db.push(db);
            }
        }
        let (b_slope, b_int) = linear_regression_slope(&beat_t, &beat_db);
        let mut sq_sum = 0.0;
        let mut max_dip = 0.0_f64;
        for (&t, &db) in beat_t.iter().zip(beat_db.iter()) {
            let trend = b_slope * t + b_int;
            let dev = db - trend;
            sq_sum += dev * dev;
            if -dev > max_dip {
                max_dip = -dev;
            }
        }
        let rms_dev = (sq_sum / (beat_t.len() as f64)).sqrt();
        // Also check late-tail beating residual (1.8..4.5 s)
        let mut late_sq = 0.0;
        for (&t, &db) in late_t.iter().zip(late_db.iter()) {
            let dev = db - (late_slope * t + late_intercept);
            late_sq += dev * dev;
        }
        let late_rms_dev = (late_sq / (late_t.len() as f64)).sqrt();

        assert!(
            (0.5..=5.0).contains(&rms_dev),
            "G5 FAIL beating deviation on {}: rms_dev={:.2} dB not in [0.5, 5.0] dB (late_dev={:.2} dB, max_dip={:.2} dB)",
            label,
            rms_dev,
            late_rms_dev,
            max_dip
        );
        assert!(
            max_dip < 12.0,
            "G5 FAIL deep cancellation hole on {}: max_dip={:.2} dB >= 12 dB",
            label,
            max_dip
        );

        println!(
            "[G5] {} early/late={:.2}x ({:.1}/{:.1} dB/s) | late_T60={:.1}s | beat_dev={:.2}dB (late={:.2}dB, max_dip={:.2}dB)",
            label, ratio, early_rate, late_rate, late_t60, rms_dev, late_rms_dev, max_dip
        );
    }
}

// ---------------------------------------------------------------------------
// Gate G6: Sympathetic Harmonic Selectivity (>= +12 dB) & Pedal Bloom (+1.5..+4.5 dB)
// ---------------------------------------------------------------------------

#[test]
fn gate_g6_sympathetic_selectivity_and_pedal_bloom() {
    let fs = 48_000.0_f64;

    // 1. Harmonic selectivity: silently hold C4 (60) vs C#4 (61), strike C3 (48) for 0.35 s,
    //    release C3, wait for C3's damper to silence C3, and compare the isolated sympathetic
    //    ring at 0.80..1.60 s (subtracting the tiny vel=1 hold baseline cleanly).
    let measure_sympathetic_ring = |held_note: u8, struck_note: u8| -> f64 {
        let mut base = GrandPiano::with_config(
            fs as f32,
            PianoConfig {
                room_mix: 0.0,
                ..PianoConfig::default()
            },
        );
        let mut combo = base.clone();

        // Hold silent key with minimum velocity (damper lifted)
        base.note_on(held_note, 1);
        combo.note_on(held_note, 1);

        // Strike exciter key strongly on combo
        combo.note_on(struck_note, 118);

        let strike_frames = (0.35 * fs) as usize;
        let _ = render_stereo(&mut base, strike_frames);
        let _ = render_stereo(&mut combo, strike_frames);

        // Release exciter key (damper lands on exciter, leaving only held_note open!)
        combo.note_off(struck_note);

        // Wait 0.45 s for exciter key's damper to mute it completely
        let settle_frames = (0.45 * fs) as usize;
        let _ = render_stereo(&mut base, settle_frames);
        let _ = render_stereo(&mut combo, settle_frames);

        // Measure isolated sympathetic ring over 0.80 s
        let meas_frames = (0.80 * fs) as usize;
        let (bl, br) = render_stereo(&mut base, meas_frames);
        let (cl, cr) = render_stereo(&mut combo, meas_frames);

        let mut sum = 0.0_f64;
        for i in 0..meas_frames {
            let dl = f64::from(cl[i] - bl[i]);
            let dr = f64::from(cr[i] - br[i]);
            sum += 0.5 * (dl * dl + dr * dr);
        }
        (sum / (meas_frames as f64)).sqrt()
    };

    let rms_harmonic = measure_sympathetic_ring(60, 48); // C4 held, C3 struck
    let rms_nonharm = measure_sympathetic_ring(61, 48); // C#4 held, C3 struck
    let selectivity_db = 20.0 * (rms_harmonic / rms_nonharm.max(1e-15)).log10();

    assert!(
        rms_harmonic > 1e-4,
        "G6 FAIL harmonic sympathetic ring too weak: {:e}",
        rms_harmonic
    );
    assert!(
        selectivity_db >= 12.0,
        "G6 FAIL sympathetic selectivity {:.2} dB < +12.0 dB (C4={:e}, C#4={:e})",
        selectivity_db,
        rms_harmonic,
        rms_nonharm
    );

    // 2. Pedal bloom: sustain pedal lifts 1–3 s halo by +1.5..+4.5 dB
    let render_halo_1_to_3s = |pedal: f32| -> f64 {
        let mut piano = GrandPiano::new(fs as f32);
        piano.control(PhysControl::Sustain, pedal);
        piano.note_on(48, 92); // C3
        piano.note_on(60, 88); // C4
        let _ = render_stereo(&mut piano, (1.0 * fs) as usize);
        let (l, r) = render_stereo(&mut piano, (2.0 * fs) as usize);
        stereo_rms(&l, &r)
    };
    let dry_halo = render_halo_1_to_3s(0.0);
    let ped_halo = render_halo_1_to_3s(1.0);
    let bloom_db = 20.0 * (ped_halo / dry_halo.max(1e-15)).log10();

    assert!(
        (1.5..=4.5).contains(&bloom_db),
        "G6 FAIL sustain pedal bloom {:.2} dB not in [1.5, 4.5] dB (dry={:.6}, pedal={:.6})",
        bloom_db,
        dry_halo,
        ped_halo
    );

    println!(
        "[G6] sympathetic_selectivity=+{:.2} dB (C4={:.5}, C#4={:.6}) | pedal_bloom=+{:.2} dB",
        selectivity_db, rms_harmonic, rms_nonharm, bloom_db
    );
}

// ---------------------------------------------------------------------------
// Gate G7: Alias-Free Longitudinal Phantoms & Nonlinearity Check (A0, C2)
// ---------------------------------------------------------------------------

#[test]
fn gate_g7_alias_free_phantoms_and_nonlinearity() {
    for &(midi, label) in &[(21u8, "A0"), (36u8, "C2")] {
        let mut gap_suppression_48k = 0.0_f64;
        let mut gap_suppression_96k = 0.0_f64;

        for &fs in &[48_000.0_f64, 96_000.0_f64] {
            let mut piano = GrandPiano::with_config(
                fs as f32,
                PianoConfig {
                    room_mix: 0.0,
                    ..PianoConfig::default()
                },
            );
            piano.note_on(midi, 127);
            let (l, r) = render_stereo(&mut piano, (0.55 * fs) as usize);
            let mono = mono_sum(&l, &r);
            let win = &mono[(0.04 * fs) as usize..(0.54 * fs) as usize];
            let fft_len = win.len().next_power_of_two();
            let pwr = power_spectrum(win, fs, fft_len);
            let bin_hz = fs / (fft_len as f64);

            let spec = *piano.key_spec(midi).unwrap();
            let f_l1 = spec.longitudinal_speed / (2.0 * spec.length_m);

            // Collect all legitimate stiff transverse partials + 3 longitudinal modes up to 13 kHz
            let mut legit_freqs = Vec::new();
            for n in 1..=250 {
                let fn_hz = stiff_partial_freq(spec.f1_hz, spec.b_inharm, n);
                if fn_hz > 13_000.0 {
                    break;
                }
                legit_freqs.push(fn_hz);
            }
            for m in 1..=3 {
                legit_freqs.push((m as f64) * f_l1);
            }

            let peak_pwr = pwr.iter().copied().fold(0.0_f64, f64::max);
            let k_lo = (4_000.0 / bin_hz).ceil() as usize;
            let k_hi = ((12_000.0 / bin_hz).floor() as usize).min(pwr.len() - 1);

            let mut max_gap_pwr = 0.0_f64;
            for k in k_lo..=k_hi {
                let f = (k as f64) * bin_hz;
                // Mask +/- 25 Hz around every legitimate stiff partial or longitudinal mode
                let near_legit = legit_freqs.iter().any(|&lf| (f - lf).abs() < 25.0);
                if !near_legit {
                    max_gap_pwr = max_gap_pwr.max(pwr[k]);
                }
            }

            let supp_db = 10.0 * (peak_pwr / max_gap_pwr.max(1e-30)).log10();
            if (fs - 48_000.0).abs() < 1.0 {
                gap_suppression_48k = supp_db;
            } else {
                gap_suppression_96k = supp_db;
            }

            assert!(
                supp_db >= 35.0,
                "G7 FAIL spurious 4-12 kHz gap energy on {} @ {} Hz: {:.1} dB < 35.0 dB",
                label,
                fs,
                supp_db
            );
        }

        println!(
            "[G7] {} 4-12kHz inter-partial suppression: 48k={:.1} dB | 96k={:.1} dB",
            label, gap_suppression_48k, gap_suppression_96k
        );
    }
}

// ---------------------------------------------------------------------------
// Gate G10: RT Zero-Alloc (Counting GlobalAlloc) & Chunk-Size Determinism
// ---------------------------------------------------------------------------

#[test]
fn gate_g10_rt_zero_alloc_and_chunk_size_determinism() {
    let fs = 48_000.0_f32;
    let mut piano = GrandPiano::new(fs);
    let mut out_l = vec![0.0_f32; 256];
    let mut out_r = vec![0.0_f32; 256];

    // Exact 0 allocations and 0 deallocations on all real-time methods
    let (allocs, deallocs) = count_rt_allocs(|| {
        piano.control(PhysControl::Sustain, 0.75);
        piano.control(PhysControl::Soft, 0.5);
        piano.control(PhysControl::Brightness, 0.6);
        piano.control(PhysControl::Volume, 0.95);
        piano.note_on(21, 110);
        piano.note_on(48, 95);
        piano.note_on(60, 88);
        piano.note_on(64, 84);
        piano.note_on(67, 86);
        piano.note_on(108, 100);
        piano.control(PhysControl::Sostenuto, 1.0);
        for _ in 0..8 {
            piano.render(&mut out_l, &mut out_r);
        }
        piano.note_on(60, 120); // re-strike active key
        piano.note_off(64);
        piano.control(PhysControl::Sustain, 0.3);
        for _ in 0..8 {
            piano.render(&mut out_l, &mut out_r);
        }
        piano.all_notes_off();
        for _ in 0..8 {
            piano.render(&mut out_l, &mut out_r);
        }
        let _ = piano.is_active();
    });

    assert_eq!(
        (allocs, deallocs),
        (0, 0),
        "G10 FAIL RT hot paths allocated/deallocated: allocs={}, deallocs={}",
        allocs,
        deallocs
    );

    // Bit-identical chunk-size determinism across [1, 17, 64, 256, 512]
    let run_with_chunk = |chunk: usize| -> (Vec<f32>, Vec<f32>) {
        let mut p = GrandPiano::new(fs);
        let total = 2048usize;
        let mut l = vec![0.0_f32; total];
        let mut r = vec![0.0_f32; total];
        let mut pos = 0usize;
        let mut did_start = false;
        let mut did_mid = false;
        let mut did_end = false;

        // Place events on exact fixed sample boundaries using exact sub-chunk splitting
        // so chunk size never shifts event sample timestamps.
        let events: &[(usize, u8)] = &[(0, 0), (512, 1), (1280, 2)];
        let mut ev_idx = 0usize;
        while pos < total {
            while ev_idx < events.len() && events[ev_idx].0 == pos {
                match events[ev_idx].1 {
                    0 => {
                        did_start = true;
                        p.control(PhysControl::Sustain, 0.65);
                        p.control(PhysControl::Soft, 0.35);
                        p.note_on(36, 100);
                        p.note_on(60, 92);
                        p.note_on(76, 85);
                    }
                    1 => {
                        did_mid = true;
                        p.control(PhysControl::Sostenuto, 1.0);
                        p.note_off(60);
                        p.note_on(67, 108);
                    }
                    _ => {
                        did_end = true;
                        p.control(PhysControl::Sustain, 0.0);
                        p.control(PhysControl::Sostenuto, 0.0);
                        p.all_notes_off();
                    }
                }
                ev_idx += 1;
            }
            let next_ev = if ev_idx < events.len() {
                events[ev_idx].0
            } else {
                total
            };
            let n = chunk.min(next_ev - pos);
            p.render(&mut l[pos..pos + n], &mut r[pos..pos + n]);
            pos += n;
        }
        assert!(did_start && did_mid && did_end);
        (l, r)
    };

    let (ref_l, ref_r) = run_with_chunk(512);
    for &chunk in &[1usize, 17, 64, 256] {
        let (cl, cr) = run_with_chunk(chunk);
        for i in 0..ref_l.len() {
            assert_eq!(
                cl[i].to_bits(),
                ref_l[i].to_bits(),
                "G10 FAIL chunk {} L mismatch at sample {}: {} vs {}",
                chunk,
                i,
                cl[i],
                ref_l[i]
            );
            assert_eq!(
                cr[i].to_bits(),
                ref_r[i].to_bits(),
                "G10 FAIL chunk {} R mismatch at sample {}: {} vs {}",
                chunk,
                i,
                cr[i],
                ref_r[i]
            );
        }
    }

    // Bonus: verify Audience perspective mirrors stereo L/R cleanly
    let mut p_player = GrandPiano::with_config(
        fs,
        PianoConfig {
            perspective: StereoPerspective::Player,
            room_mix: 0.0,
            ..PianoConfig::default()
        },
    );
    let mut p_aud = GrandPiano::with_config(
        fs,
        PianoConfig {
            perspective: StereoPerspective::Audience,
            room_mix: 0.0,
            ..PianoConfig::default()
        },
    );
    p_player.note_on(28, 100); // bass note (left in Player, right in Audience)
    p_aud.note_on(28, 100);
    let (pl, pr) = render_stereo(&mut p_player, 4096);
    let (al, ar) = render_stereo(&mut p_aud, 4096);
    let pl_rms = stereo_rms(&pl, &pl);
    let pr_rms = stereo_rms(&pr, &pr);
    let al_rms = stereo_rms(&al, &al);
    let ar_rms = stereo_rms(&ar, &ar);
    assert!(
        pl_rms > pr_rms && ar_rms > al_rms,
        "Stereo perspective check failed: Player L={:.5} R={:.5}, Audience L={:.5} R={:.5}",
        pl_rms,
        pr_rms,
        al_rms,
        ar_rms
    );

    println!("[G10] allocs=0 deallocs=0 | bit-identical across [1, 17, 64, 256, 512] | ORTF Player/Audience OK");
}

// ---------------------------------------------------------------------------
// Polish regression tests
// ---------------------------------------------------------------------------

fn band_energy(samples: &[f64], fs: f64, lo: f64, hi: f64) -> f64 {
    let fft_len = samples.len().next_power_of_two().clamp(2048, 65536);
    let pwr = power_spectrum(samples, fs, fft_len);
    let bin_hz = fs / (fft_len as f64);
    pwr.iter()
        .enumerate()
        .filter(|(k, _)| {
            let f = (*k as f64) * bin_hz;
            f >= lo && f < hi
        })
        .map(|(_, p)| *p)
        .sum()
}

fn db(x: f64) -> f64 {
    10.0 * x.max(1e-30).log10()
}

/// Mono band-energy ratio `[2, 8] kHz / total` (dB) over the first 30 ms of a struck key.
fn strike_bite_db(midi: u8, vel: u8) -> f64 {
    let fs = 48_000.0_f64;
    let mut p = GrandPiano::new(fs as f32);
    p.note_on(midi, vel);
    let (l, r) = render_stereo(&mut p, (0.030 * fs) as usize);
    let mono = mono_sum(&l, &r);
    db(band_energy(&mono, fs, 2000.0, 8000.0) / band_energy(&mono, fs, 20.0, 20000.0).max(1e-30))
}

fn note_rms_db(midi: u8, vel: u8, soft: f32) -> f64 {
    let fs = 48_000.0_f64;
    let mut p = GrandPiano::new(fs as f32);
    p.control(PhysControl::Soft, soft);
    p.note_on(midi, vel);
    let (l, r) = render_stereo(&mut p, (0.5 * fs) as usize);
    20.0 * stereo_rms(&l, &r).log10()
}

#[test]
fn polish_ff_strikes_carry_more_hammer_bite_than_pp_and_the_pp_floor_is_audible() {
    for &(midi, min_rise) in &[(48u8, 20.0), (60, 20.0), (84, 6.0)] {
        let rise = strike_bite_db(midi, 120) - strike_bite_db(midi, 20);
        assert!(rise > min_rise, "midi {midi}: 2-8 kHz share rises only {rise:.1} dB from pp to ff");
    }
    let (pp, ff) = (note_rms_db(60, 20, 0.0), note_rms_db(60, 120, 0.0));
    assert!((30.0..=34.0).contains(&(ff - pp)), "pp..ff range {:.1} dB", ff - pp);
    assert!(pp > -50.0, "pp note at {pp:.1} dBFS: floor too deep");
}

#[test]
fn polish_una_corda_is_softer_and_darker() {
    let fs = 48_000.0_f64;
    let mut stats = [(0.0, 0.0); 2];
    for (i, &soft) in [0.0f32, 1.0].iter().enumerate() {
        let mut p = GrandPiano::new(fs as f32);
        p.control(PhysControl::Soft, soft);
        for _ in 0..200 {
            let (mut a, mut b) = ([0.0f32; 64], [0.0f32; 64]);
            p.render(&mut a, &mut b);
        }
        p.note_on(60, 80);
        let (l, r) = render_stereo(&mut p, (0.5 * fs) as usize);
        stats[i] = (20.0 * stereo_rms(&l, &r).log10(), spectral_centroid_hz(&mono_sum(&l, &r)[480..], fs));
    }
    assert!(stats[0].0 - stats[1].0 > 2.0, "una corda only {:.1} dB softer", stats[0].0 - stats[1].0);
    assert!(stats[1].1 < 0.92 * stats[0].1, "una corda centroid {:.0} Hz vs {:.0} Hz", stats[1].1, stats[0].1);
}

#[test]
fn polish_half_pedal_damps_highs_before_lows() {
    let fs = 48_000.0_f64;
    let mut hi_over_lo = [0.0; 2];
    for (i, &ped) in [0.0f32, 0.5].iter().enumerate() {
        let mut p = GrandPiano::new(fs as f32);
        p.note_on(48, 90);
        let _ = render_stereo(&mut p, (0.5 * fs) as usize);
        p.control(PhysControl::Sustain, ped);
        let _ = render_stereo(&mut p, 2400);
        p.note_off(48);
        let _ = render_stereo(&mut p, 4800);
        let (l, r) = render_stereo(&mut p, (0.4 * fs) as usize);
        let mono = mono_sum(&l, &r);
        hi_over_lo[i] = db(band_energy(&mono, fs, 1500.0, 6000.0) / band_energy(&mono, fs, 100.0, 600.0));
    }
    assert!(hi_over_lo[1] < hi_over_lo[0] - 10.0, "half pedal hi/lo {:.1} dB vs released {:.1} dB", hi_over_lo[1], hi_over_lo[0]);
}

#[test]
fn polish_stereo_perspective_runs_bass_left_to_treble_right_around_a_mono_core() {
    let fs = 48_000.0_f64;
    let pan = |midi: u8| {
        let mut p = GrandPiano::new(fs as f32);
        p.note_on(midi, 80);
        let (l, r) = render_stereo(&mut p, fs as usize);
        let (mut sl, mut sr, mut slr) = (0.0, 0.0, 0.0);
        for i in 0..l.len() {
            let (a, b) = (f64::from(l[i]), f64::from(r[i]));
            sl += a * a;
            sr += b * b;
            slr += a * b;
        }
        (db(sl / sr), slr / (sl * sr).sqrt())
    };
    assert!(pan(24).0 > 3.0 && pan(36).0 > 2.0, "bass is not left of centre");
    assert!(pan(96).0 < -5.0, "treble is not right of centre");
    for midi in [36u8, 48, 60, 72] {
        assert!(pan(midi).1 > 0.99, "midi {midi}: mono core correlation {:.3}", pan(midi).1);
    }
}

// ---------------------------------------------------------------------------
// v3 piano timbre: living partials, metallic attack, individual instruments
// ---------------------------------------------------------------------------

/// dB envelope of one partial (Hann DTFT, `win_s` window, `hop_s` hop) over a mono signal.
fn v3_partial_env_db(mono: &[f64], fs: f64, freq: f64, win_s: f64, hop_s: f64) -> Vec<(f64, f64)> {
    let win = (win_s * fs) as usize;
    let hop = (hop_s * fs) as usize;
    let mut out = Vec::new();
    let mut pos = 0;
    while pos + win <= mono.len() {
        let mag = dtft_mag_hann(&mono[pos..pos + win], fs, freq);
        out.push(((pos as f64 + 0.5 * win as f64) / fs, 20.0 * mag.max(1e-12).log10()));
        pos += hop;
    }
    out
}

/// Beating of an envelope: peak-to-peak (dB) and mean period (s) of the residual left after
/// removing a `trend_s`-wide moving average, over `t0..t1`.
fn v3_beat_stats(env: &[(f64, f64)], hop_s: f64, trend_s: f64, t0: f64, t1: f64) -> (f64, f64) {
    let half = ((0.5 * trend_s / hop_s) as usize).max(1);
    let mut res = Vec::new();
    for i in half..env.len().saturating_sub(half) {
        let (t, d) = env[i];
        if t < t0 || t > t1 {
            continue;
        }
        let m: f64 = env[i - half..=i + half].iter().map(|e| e.1).sum::<f64>() / (2 * half + 1) as f64;
        res.push((t, d - m));
    }
    if res.len() < 4 {
        return (0.0, 0.0);
    }
    let lo = res.iter().map(|e| e.1).fold(f64::MAX, f64::min);
    let hi = res.iter().map(|e| e.1).fold(f64::MIN, f64::max);
    let crossings = res.windows(2).filter(|w| (w[0].1 < 0.0) != (w[1].1 < 0.0)).count();
    let span = res[res.len() - 1].0 - res[0].0;
    (hi - lo, if crossings >= 2 { 2.0 * span / crossings as f64 } else { 0.0 })
}

/// Beat depth (dB peak-to-peak) and period (s) of partials `n_lo..=n_hi` of a v80 note held 6 s.
fn v3_partial_beats(midi: u8, n_lo: usize, n_hi: usize) -> Vec<(f64, f64)> {
    let fs = 48_000.0_f64;
    let mut p = GrandPiano::new(fs as f32);
    p.note_on(midi, 80);
    let (l, r) = render_stereo(&mut p, (6.0 * fs) as usize);
    let mono = mono_sum(&l, &r);
    let spec = *p.key_spec(midi).unwrap();
    (n_lo..=n_hi)
        .map(|n| {
            let env = v3_partial_env_db(&mono, fs, stiff_partial_freq(spec.f1_hz, spec.b_inharm, n), 0.15, 0.05);
            v3_beat_stats(&env, 0.05, 2.4, 0.5, 4.0)
        })
        .collect()
}

/// `(partials 2..=10 over the fundamental, share of 2*f1..12 kHz)` in dB for the strike (30 ms
/// before to 60 ms after) and for the sustain (0.7..1.7 s) of one struck key.
fn v3_attack_and_sustain(midi: u8, vel: u8) -> [(f64, f64); 2] {
    let fs = 48_000.0_f64;
    let mut p = GrandPiano::new(fs as f32);
    // The window starts before the strike so the Blackman-Harris taper keeps the contact transient.
    let _ = render_stereo(&mut p, (0.03 * fs) as usize);
    p.note_on(midi, vel);
    let (l, r) = render_stereo(&mut p, (1.7 * fs) as usize);
    let mono = mono_sum(&l, &r);
    let spec = *p.key_spec(midi).unwrap();
    [(0.0, 0.09), (0.7, 1.7)].map(|(a, b)| {
        let x = &mono[(a * fs) as usize..(b * fs) as usize];
        let part = |n: usize| {
            let f = stiff_partial_freq(spec.f1_hz, spec.b_inharm, n);
            if f > 0.45 * fs { 0.0 } else { band_energy(x, fs, f * 0.96, f * 1.04) }
        };
        let up: f64 = (2..=10).map(part).sum();
        let hf = band_energy(x, fs, 2.0 * spec.f1_hz.max(1000.0), 12000.0) / band_energy(x, fs, 20.0, 20000.0);
        (db(up / part(1)), db(hf))
    })
}

#[test]
fn v3_piano_unison_beating_fans_out_per_partial_in_the_bass_and_the_mid_register() {
    // v2 left the C2 course static (partials 2..=5 moved 0.0..2.5 dB); mid keys already beat.
    let c2 = v3_partial_beats(36, 3, 5);
    for (i, &(depth, _)) in c2.iter().enumerate() {
        assert!(depth >= 3.0, "C2 partial {} beats only {depth:.1} dB", i + 3);
    }
    for &(midi, label) in &[(60u8, "C4"), (69, "A4")] {
        let beats = v3_partial_beats(midi, 2, 6);
        for (i, &(depth, period)) in beats.iter().enumerate() {
            assert!(depth >= 3.0, "{label} partial {} beats only {depth:.1} dB", i + 2);
            assert!((0.3..=5.0).contains(&period), "{label} partial {} beats every {period:.2} s", i + 2);
        }
        let periods: Vec<f64> = beats.iter().map(|b| b.1).collect();
        let (lo, hi) = periods.iter().fold((f64::MAX, f64::MIN), |(l, h), &p| (l.min(p), h.max(p)));
        assert!(hi > 1.4 * lo, "{label} partials share one beat rate: {periods:?}");
    }
}

#[test]
fn v3_piano_attack_is_metallic_then_darkens_to_a_clean_tail() {
    // v2 attacks at v60/v100: C6 partials 2..10 sat -22.6/-19.4 dB under the fundamental.
    for &(midi, vel, min_attack) in &[(84u8, 60u8, -19.5), (84, 100, -17.5)] {
        let [attack, sustain] = v3_attack_and_sustain(midi, vel);
        assert!(attack.0 > min_attack, "midi {midi} v{vel}: attack partials at {:.1} dB", attack.0);
        assert!(sustain.0 < attack.0 - 8.0, "midi {midi} v{vel}: tail {:.1} dB vs attack {:.1} dB", sustain.0, attack.0);
    }
    // Mid register: the 2 kHz+ share dies away during the note instead of sitting as a static shelf.
    let [attack, sustain] = v3_attack_and_sustain(60, 100);
    assert!(sustain.1 < attack.1 - 12.0, "C4 2k+ share {:.1} dB in the tail vs {:.1} dB at the strike", sustain.1, attack.1);
}

#[test]
fn v3_piano_chords_are_softer_at_the_top_and_brighter_when_played_gently_than_in_v2() {
    // v2: v60 chord 3-8 kHz at -49.3 dB re total, v110 chord at -37.1 dB (glassy edge).
    let share = |vel: u8| {
        let fs = 48_000.0_f64;
        let mut p = GrandPiano::new(fs as f32);
        for &m in &[60u8, 64, 67, 72] {
            p.note_on(m, vel);
        }
        let (l, r) = render_stereo(&mut p, fs as usize);
        let mono = mono_sum(&l, &r);
        db(band_energy(&mono, fs, 3000.0, 8000.0) / band_energy(&mono, fs, 20.0, 20000.0))
    };
    let (soft, loud) = (share(60), share(110));
    assert!(soft > -47.5, "v60 chord 3-8 kHz share {soft:.1} dB");
    assert!(loud < -36.0, "v110 chord 3-8 kHz share {loud:.1} dB");
    assert!(loud > soft + 5.0, "v110 chord is not brighter than v60: {loud:.1} vs {soft:.1} dB");
}

#[test]
fn v3_piano_repeated_strikes_of_one_key_are_not_clones() {
    let fs = 48_000.0_f64;
    for &midi in &[48u8, 60, 84] {
        let mut p = GrandPiano::new(fs as f32);
        let spec = *p.key_spec(midi).unwrap();
        let mut amps = Vec::new();
        for _ in 0..2 {
            p.reset();
            p.note_on(midi, 80);
            let (l, r) = render_stereo(&mut p, (1.2 * fs) as usize);
            let mono = mono_sum(&l, &r);
            let x = &mono[(0.2 * fs) as usize..(1.0 * fs) as usize];
            let a: Vec<f64> = (1..=8)
                .map(|n| db(band_energy(x, fs, stiff_partial_freq(spec.f1_hz, spec.b_inharm, n) * 0.97, stiff_partial_freq(spec.f1_hz, spec.b_inharm, n) * 1.03)))
                .collect();
            amps.push(a);
        }
        let diff: f64 = (0..8).map(|i| (amps[0][i] - amps[1][i]).abs()).sum::<f64>() / 8.0;
        // v2 repeated the same partial balance to 0.1-0.2 dB.
        assert!((0.3..=3.0).contains(&diff), "midi {midi}: two strikes differ by {diff:.2} dB per partial");
    }
}

#[test]
fn v3_piano_dampers_seat_differently_on_every_release_and_the_action_thumps() {
    let fs = 48_000.0_f64;
    let mut p = GrandPiano::new(fs as f32);
    let mut slopes = Vec::new();
    for _ in 0..6 {
        p.note_on(48, 80);
        let _ = render_stereo(&mut p, fs as usize);
        p.note_off(48);
        let (l, r) = render_stereo(&mut p, (0.1 * fs) as usize);
        let rms = |a: usize, b: usize| stereo_rms(&l[a..b], &r[a..b]);
        slopes.push(20.0 * (rms(0, 2400) / rms(2400, 4800)).log10());
        let _ = render_stereo(&mut p, (3.0 * fs) as usize);
    }
    let mean = slopes.iter().sum::<f64>() / 6.0;
    let sd = (slopes.iter().map(|s| (s - mean) * (s - mean)).sum::<f64>() / 6.0).sqrt();
    // v2 landed every damper alike (spread 0.01 dB).
    assert!(sd > 0.2, "release seating spread {sd:.2} dB over {slopes:?}");

    // Key-bottom thump: the first 15 ms of a C5 carry audible energy below 120 Hz (v2: -44.8 dB).
    let mut p = GrandPiano::new(fs as f32);
    p.note_on(72, 80);
    let (l, r) = render_stereo(&mut p, (0.015 * fs) as usize);
    let mono = mono_sum(&l, &r);
    let a = 1.0 - (-TAU * 120.0 / fs).exp();
    let mut state = [0.0_f64; 4];
    let (mut low, mut full) = (0.0, 0.0);
    for &x in &mono {
        let mut y = x;
        for s in &mut state {
            *s += a * (y - *s);
            y = *s;
        }
        low += y * y;
        full += x * x;
    }
    assert!(db(low / full) > -40.0, "C5 below-120 Hz share {:.1} dB", db(low / full));
}

#[test]
fn v3_piano_level_and_peak_stay_in_the_family_window() {
    // v2: -28.1 dBFS, triad peak 0.814.
    let (rms, single, triad) = v3_piano_levels(|| GrandPiano::new(48_000.0));
    assert!((-29.0..=-27.0).contains(&rms), "mezzo-forte {rms:.1} dBFS");
    assert!(single < 0.85 && triad < 0.85, "peaks {single:.3} / {triad:.3}");
}

#[test]
fn v3_piano_fortissimo_single_notes_keep_headroom_below_the_clipper() {
    // v2 peaked at 0.75 (v120); v3's treble bite had pushed D#5 past 1.1 into the output clipper.
    let fs = 48_000.0_f64;
    for &midi in &[48u8, 64, 75, 76, 84, 96] {
        let mut p = GrandPiano::new(fs as f32);
        p.note_on(midi, 120);
        let (l, r) = render_stereo(&mut p, (0.6 * fs) as usize);
        let peak = l.iter().chain(r.iter()).fold(0.0_f64, |m, &v| m.max(f64::from(v).abs()));
        assert!(peak < 0.85, "midi {midi}: v120 peak {peak:.3} at Volume 1");
    }
}

#[test]
fn v3_piano_individuals_differ_but_keep_pitch_and_level() {
    let fs = 48_000.0_f64;
    let render = |variation: u64, midi: u8| {
        let mut p = GrandPiano::with_variation(fs as f32, variation);
        p.note_on(midi, 80);
        let (l, r) = render_stereo(&mut p, fs as usize);
        (l, r)
    };
    let reference = {
        let mut p = GrandPiano::new(fs as f32);
        p.note_on(60, 80);
        render_stereo(&mut p, fs as usize)
    };
    assert!(render(0, 60) == reference, "variation 0 is not the reference piano");
    assert!(render(7, 60) != reference, "variation 7 is a clone of the reference piano");
    assert!(render(7, 60) != render(8, 60), "variations 7 and 8 are clones");
    for &midi in &[36u8, 60, 84] {
        let (l0, r0) = render(0, midi);
        let (l1, r1) = render(7, midi);
        let level = 20.0 * (stereo_rms(&l1, &r1) / stereo_rms(&l0, &r0)).log10();
        assert!(level.abs() < 1.0, "midi {midi}: variation changes the level by {level:.2} dB");
        let target = railsback_freq_hz(midi, PianoPreset::ConcertGrand, 440.0);
        let mono = mono_sum(&l1, &r1);
        let (f, _) = find_peak_freq_near(&mono[2400..], fs, target, 0.03);
        assert!(cents_error(f, target).abs() < 2.0, "midi {midi}: varied pitch {:.2} cents off", cents_error(f, target));
    }
}

/// Mezzo-forte level (dBFS, 0.2..1.2 s of one v80 G3), the single v110 G3 peak and the sustained
/// v96 triad peak, as the family level gate plays the piano.
fn v3_piano_levels(piano: impl Fn() -> GrandPiano) -> (f64, f64, f64) {
    let fs = 48_000.0_f64;
    let mut p = piano();
    p.note_on(55, 80);
    let (l, r) = render_stereo(&mut p, (1.2 * fs) as usize);
    let (a, b) = ((0.2 * fs) as usize, (1.2 * fs) as usize);
    let rms_db = 20.0 * stereo_rms(&l[a..b], &r[a..b]).log10();
    let peak = |l: &[f32], r: &[f32]| l.iter().chain(r.iter()).fold(0.0_f64, |m, &v| m.max(f64::from(v).abs()));
    let mut p = piano();
    p.note_on(55, 110);
    let (l, r) = render_stereo(&mut p, (0.8 * fs) as usize);
    let single = peak(&l, &r);
    let mut p = piano();
    p.control(PhysControl::Sustain, 1.0);
    for step in [0u8, 4, 7] {
        p.note_on(55 + step, 96);
    }
    let (l, r) = render_stereo(&mut p, (0.8 * fs) as usize);
    (rms_db, single, peak(&l, &r))
}
