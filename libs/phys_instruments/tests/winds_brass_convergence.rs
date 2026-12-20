//! Quantitative acoustic convergence & real-time safety test suite for the
//! 10 physical-modeling woodwind and brass instruments (Gates G1, G2, G3, G4,
//! G7, G8, and G10 from the Clean-Room Mathematical Acoustics Specification).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::f64::consts::TAU;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use makepad_phys_instruments::brass::{french_horn, trombone, trumpet, tuba, BrassInstrument, BrassKind};
use makepad_phys_instruments::woodwind::{
    Bassoon, Clarinet, ConcertFlute, Oboe, Saxophone, WillowFlute,
};
use makepad_phys_instruments::{midi_to_hz, PhysControl, PhysInstrument, PhysicalKind};

// ---------------------------------------------------------------------------
// Global counting allocator for Gate G10 (RT zero-alloc proof)
// ---------------------------------------------------------------------------

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static DEALLOCS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static TRACKING_THIS_THREAD: Cell<bool> = const { Cell::new(false) };
}

struct CountingAlloc;

#[inline]
fn is_tracking_current_thread() -> bool {
    TRACKING.load(Ordering::Relaxed)
        && TRACKING_THIS_THREAD.try_with(|c| c.get()).unwrap_or(false)
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if is_tracking_current_thread() {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if is_tracking_current_thread() {
            DEALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if is_tracking_current_thread() {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

// ---------------------------------------------------------------------------
// Instrument table & DSP analysis helpers (zero external deps!)
// ---------------------------------------------------------------------------

struct InstrumentSpec {
    name: &'static str,
    low_note: u8,
    high_note: u8,
    mid_note: u8,
    g4_notes: [u8; 3],
    make: fn(f32) -> Box<dyn PhysInstrument>,
}

const INSTRUMENTS: &[InstrumentSpec] = &[
    InstrumentSpec {
        name: "willow_flute",
        low_note: 62,  // D4
        high_note: 98, // D7
        mid_note: 74,  // D5
        g4_notes: [62, 74, 86],
        make: |fs| Box::new(WillowFlute::new(fs)),
    },
    InstrumentSpec {
        name: "concert_flute",
        low_note: 60,  // C4
        high_note: 96, // C7
        mid_note: 72,  // C5
        g4_notes: [60, 72, 84],
        make: |fs| Box::new(ConcertFlute::new(fs)),
    },
    InstrumentSpec {
        name: "clarinet",
        low_note: 50,  // D3
        high_note: 91, // G6
        mid_note: 64,  // E4
        g4_notes: [52, 64, 79],
        make: |fs| Box::new(Clarinet::new(fs)),
    },
    InstrumentSpec {
        name: "saxophone",
        low_note: 49,  // Db3
        high_note: 80, // Ab5
        mid_note: 62,  // D4
        g4_notes: [50, 62, 74],
        make: |fs| Box::new(Saxophone::new(fs)),
    },
    InstrumentSpec {
        name: "oboe",
        low_note: 58,  // Bb3
        high_note: 91, // G6
        mid_note: 72,  // C5
        g4_notes: [60, 72, 84],
        make: |fs| Box::new(Oboe::new(fs)),
    },
    InstrumentSpec {
        name: "bassoon",
        low_note: 34,  // Bb1
        high_note: 75, // Eb5
        mid_note: 50,  // D3
        g4_notes: [38, 50, 64],
        make: |fs| Box::new(Bassoon::new(fs)),
    },
    InstrumentSpec {
        name: "trumpet",
        low_note: 52,  // E3
        high_note: 84, // C6
        mid_note: 67,  // G4
        g4_notes: [55, 67, 79],
        make: |fs| Box::new(trumpet(fs)),
    },
    InstrumentSpec {
        name: "french_horn",
        low_note: 41,  // F2
        high_note: 77, // F5
        mid_note: 60,  // C4
        g4_notes: [45, 60, 72],
        make: |fs| Box::new(french_horn(fs)),
    },
    InstrumentSpec {
        name: "trombone",
        low_note: 40,  // E2
        high_note: 70, // Bb4
        mid_note: 55,  // G3
        g4_notes: [43, 55, 67],
        make: |fs| Box::new(trombone(fs)),
    },
    InstrumentSpec {
        name: "tuba",
        low_note: 26,  // D1
        high_note: 65, // F4
        mid_note: 45,  // A2
        g4_notes: [31, 45, 58],
        make: |fs| Box::new(tuba(fs)),
    },
];

/// In-place radix-2 Cooley-Tukey FFT (`len` must be a power of two).
fn fft_in_place(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);

    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while (j & bit) != 0 {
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
        let wlen_r = ang.cos();
        let wlen_i = ang.sin();
        let half = len >> 1;
        for start in (0..n).step_by(len) {
            let mut wr = 1.0;
            let mut wi = 0.0;
            for k in 0..half {
                let u_r = re[start + k];
                let u_i = im[start + k];
                let v_r = re[start + k + half] * wr - im[start + k + half] * wi;
                let v_i = re[start + k + half] * wi + im[start + k + half] * wr;
                re[start + k] = u_r + v_r;
                im[start + k] = u_i + v_i;
                re[start + k + half] = u_r - v_r;
                im[start + k + half] = u_i - v_i;
                let next_wr = wr * wlen_r - wi * wlen_i;
                wi = wr * wlen_i + wi * wlen_r;
                wr = next_wr;
            }
        }
        len <<= 1;
    }
}

/// Compute Hann-windowed one-sided magnitude spectrum (`n_fft` power of two).
fn magnitude_spectrum(signal: &[f64], n_fft: usize) -> Vec<f64> {
    let mut re = vec![0.0_f64; n_fft];
    let mut im = vec![0.0_f64; n_fft];
    let len = signal.len().min(n_fft);
    let denom = (len.saturating_sub(1)).max(1) as f64;
    for i in 0..len {
        let w = 0.5 * (1.0 - (TAU * (i as f64) / denom).cos());
        re[i] = signal[i] * w;
    }
    fft_in_place(&mut re, &mut im);
    let scale = 2.0 / (len as f64).max(1.0);
    (0..=n_fft / 2)
        .map(|k| re[k].hypot(im[k]) * scale)
        .collect()
}

/// Parabolic log-magnitude peak interpolation around bin `k`.
fn parabolic_bin(mag: &[f64], k: usize) -> f64 {
    if k == 0 || k + 1 >= mag.len() {
        return k as f64;
    }
    let y_m = (mag[k - 1].max(1e-18)).ln();
    let y_0 = (mag[k].max(1e-18)).ln();
    let y_p = (mag[k + 1].max(1e-18)).ln();
    let denom = y_m - 2.0 * y_0 + y_p;
    if denom.abs() < 1e-15 {
        return k as f64;
    }
    let delta = (0.5 * (y_m - y_p) / denom).clamp(-0.5, 0.5);
    (k as f64) + delta
}

/// Detect fundamental frequency around `expected_hz` (searching +/- 18% around `expected_hz`,
/// also verifying the detected fundamental isn't buried below noise).
fn measure_pitch_near(signal: &[f64], fs: f64, expected_hz: f64) -> (f64, f64) {
    let base_fft = if expected_hz < 200.0 { 32_768 } else { 16_384 };
    let n_fft = if fs > 60_000.0 { base_fft * 2 } else { base_fft };
    let mag = magnitude_spectrum(signal, n_fft);
    let bin_hz = fs / (n_fft as f64);

    let lo_bin = ((expected_hz * 0.82 / bin_hz).floor() as usize).max(2);
    let hi_bin = ((expected_hz * 1.18 / bin_hz).ceil() as usize).min(mag.len() - 2);
    let mut best_k = lo_bin;
    let mut best_v = 0.0_f64;
    for k in lo_bin..=hi_bin {
        if mag[k] > best_v {
            best_v = mag[k];
            best_k = k;
        }
    }
    let f_est = parabolic_bin(&mag, best_k) * bin_hz;
    (f_est, best_v)
}

/// Measure strongest global pitch peak in `[min_hz, max_hz]` (used for Willow Flute
/// harmonic overblow & octave drop verification without biasing toward an expected pitch!).
fn measure_dominant_pitch(signal: &[f64], fs: f64, min_hz: f64, max_hz: f64) -> (f64, f64) {
    let n_fft = 16_384usize;
    let mag = magnitude_spectrum(signal, n_fft);
    let bin_hz = fs / (n_fft as f64);

    let lo_bin = ((min_hz / bin_hz).floor() as usize).max(2);
    let hi_bin = ((max_hz / bin_hz).ceil() as usize).min(mag.len() - 2);
    let mut max_v = 0.0_f64;
    let mut max_k = lo_bin;
    for k in lo_bin..=hi_bin {
        if mag[k] > max_v {
            max_v = mag[k];
            max_k = k;
        }
    }
    // Check if there is a clear fundamental at half the strongest peak (e.g., strong 2nd/3rd
    // harmonic on stopped flute or brass): only prefer lower peak if it's >= 35% of global max.
    let mut best_k = max_k;
    for div in [3usize, 2usize] {
        let cand = max_k / div;
        if cand >= lo_bin + 1 && cand + 1 <= hi_bin {
            let mut local_k = cand;
            let mut local_v = 0.0;
            for k in (cand - 2).max(lo_bin)..=(cand + 2).min(hi_bin) {
                if mag[k] > local_v {
                    local_v = mag[k];
                    local_k = k;
                }
            }
            if local_v >= 0.35 * max_v {
                best_k = local_k;
                break;
            }
        }
    }
    let f_est = parabolic_bin(&mag, best_k) * bin_hz;
    (f_est, mag[best_k])
}

#[inline]
fn cents_diff(measured: f64, target: f64) -> f64 {
    1200.0 * (measured / target).log2()
}

fn render_mono(inst: &mut dyn PhysInstrument, frames: usize) -> Vec<f64> {
    let mut out_l = vec![0.0_f32; frames];
    let mut out_r = vec![0.0_f32; frames];
    inst.render(&mut out_l, &mut out_r);
    out_l
        .iter()
        .zip(out_r.iter())
        .map(|(&l, &r)| 0.5 * (f64::from(l) + f64::from(r)))
        .collect()
}

fn render_stereo(inst: &mut dyn PhysInstrument, frames: usize) -> (Vec<f32>, Vec<f32>) {
    let mut out_l = vec![0.0_f32; frames];
    let mut out_r = vec![0.0_f32; frames];
    inst.render(&mut out_l, &mut out_r);
    (out_l, out_r)
}

fn stereo_rms(l: &[f32], r: &[f32]) -> f64 {
    let n = l.len().min(r.len()).max(1);
    let mut sum = 0.0_f64;
    for i in 0..n {
        let lv = f64::from(l[i]);
        let rv = f64::from(r[i]);
        sum += 0.5 * (lv * lv + rv * rv);
    }
    (sum / (n as f64)).sqrt()
}

fn spectral_centroid(signal: &[f64], fs: f64) -> f64 {
    let n_fft = 8192usize;
    let mag = magnitude_spectrum(signal, n_fft);
    let bin_hz = fs / (n_fft as f64);
    let mut num = 0.0_f64;
    let mut den = 0.0_f64;
    for (k, &m) in mag.iter().enumerate().skip(1) {
        let f = (k as f64) * bin_hz;
        if f > 16_000.0 {
            break;
        }
        let w = m * m;
        num += f * w;
        den += w;
    }
    if den > 1e-24 {
        num / den
    } else {
        0.0
    }
}

/// Measure onset time (in ms) until short-window RMS reaches -6 dB (0.5x) of steady RMS.
fn measure_onset_ms(signal: &[f64], fs: f64) -> (f64, f64) {
    let n = signal.len();
    let steady_start = ((0.18 * fs) as usize).min(n / 2);
    let steady_end = n;
    let mut steady_sq = 0.0;
    for &x in &signal[steady_start..steady_end] {
        steady_sq += x * x;
    }
    let steady_rms = (steady_sq / ((steady_end - steady_start).max(1) as f64)).sqrt();
    if steady_rms < 1e-5 {
        return (f64::INFINITY, steady_rms);
    }

    let win = ((0.008 * fs).round() as usize).max(32);
    let hop = ((0.002 * fs).round() as usize).max(16);
    let thresh = 0.5 * steady_rms; // -6 dB
    let mut pos = 0usize;
    while pos + win <= n {
        let mut sq = 0.0;
        for &x in &signal[pos..pos + win] {
            sq += x * x;
        }
        let rms = (sq / (win as f64)).sqrt();
        if rms >= thresh {
            let center_sec = ((pos + win / 2) as f64) / fs;
            return (center_sec * 1000.0, steady_rms);
        }
        pos += hop;
    }
    (f64::INFINITY, steady_rms)
}

// ---------------------------------------------------------------------------
// Gate G1 — Pitch Accuracy (+/- 2.0 cents across playable compass)
// ---------------------------------------------------------------------------

#[test]
fn g1_pitch_accuracy_across_all_ten_instruments() {
    let fs = 48_000.0_f64;
    let mut failures = Vec::new();

    for spec in INSTRUMENTS {
        let inst = (spec.make)(fs as f32);
        assert_eq!(inst.name(), spec.name);
        assert!((f64::from(inst.sample_rate()) - fs).abs() < 1e-3);

        // Sample 6 evenly spaced pitches spanning 100% of the instrument's playable compass.
        let span = (spec.high_note - spec.low_note) as f64;
        let mut max_err = 0.0_f64;
        let mut worst_signed = 0.0_f64;
        let mut worst_note = spec.low_note;

        for idx in 0..6 {
            let note = spec.low_note + ((span * (idx as f64) / 5.0).round() as u8);
            let target_hz = midi_to_hz(note);
            let mut voice_inst = (spec.make)(fs as f32);
            voice_inst.note_on(note, 90);
            let total = if target_hz < 90.0 {
                (0.85 * fs) as usize
            } else {
                (0.50 * fs) as usize
            };
            let sig = render_mono(voice_inst.as_mut(), total);
            let skip = (0.14 * fs) as usize;
            let (meas_hz, amp) = measure_pitch_near(&sig[skip..], fs, target_hz);
            if amp <= 5e-4 {
                failures.push(format!(
                    "{} MIDI {} ({:.1} Hz): silent/weak amp={:.6}",
                    spec.name, note, target_hz, amp
                ));
                continue;
            }
            let signed = cents_diff(meas_hz, target_hz);
            let err = signed.abs();
            if err > max_err {
                max_err = err;
                worst_signed = signed;
                worst_note = note;
            }
            if err > 2.0 {
                failures.push(format!(
                    "{} MIDI {}: target={:.3} Hz, meas={:.3} Hz, err={:+.3} c",
                    spec.name, note, target_hz, meas_hz, signed
                ));
            }
        }
        eprintln!(
            "[G1] {:14} max_err={:.3} c (signed {:+.3} c at MIDI {})",
            spec.name, max_err, worst_signed, worst_note
        );
    }
    assert!(failures.is_empty(), "G1 failures:\n{}", failures.join("\n"));
}

// ---------------------------------------------------------------------------
// Gate G2 — Sample-Rate Invariance (44.1 kHz vs 48 kHz vs 96 kHz)
// ---------------------------------------------------------------------------

#[test]
fn g2_sample_rate_invariance_44k1_48k_96k() {
    let rates = [44_100.0_f64, 48_000.0_f64, 96_000.0_f64];

    // Standard 1/3-octave center frequencies from 100 Hz to 10 kHz (bands cover 80 Hz..12 kHz).
    let band_centers: [f64; 21] = [
        100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0, 500.0, 630.0, 800.0, 1000.0, 1250.0,
        1600.0, 2000.0, 2500.0, 3150.0, 4000.0, 5000.0, 6300.0, 8000.0, 10_000.0,
    ];

    let mut failures = Vec::new();
    for spec in INSTRUMENTS {
        let note = spec.mid_note;
        let target_hz = midi_to_hz(note);
        let mut pitches = [0.0_f64; 3];
        let mut band_dbs = [[0.0_f64; 21]; 3];
        let mut t60s = [0.0_f64; 3];

        for (r_idx, &fs) in rates.iter().enumerate() {
            let mut inst = (spec.make)(fs as f32);
            inst.note_on(note, 92);
            let hold_n = (0.48 * fs) as usize;
            let hold = render_mono(inst.as_mut(), hold_n);
            inst.note_off(note);
            let rel_n = (0.45 * fs) as usize;
            let rel = render_mono(inst.as_mut(), rel_n);

            let skip = (0.14 * fs) as usize;
            let steady = &hold[skip..];
            let (meas_hz, amp) = measure_pitch_near(steady, fs, target_hz);
            assert!(amp > 5e-4, "G2: {} silent at {} Hz", spec.name, fs);
            pitches[r_idx] = meas_hz;

            // Compute ANSI S1.11 3rd-order Butterworth 1/3-octave band RMS in dB across 80 Hz..12 kHz
            // (smooth physical filter weighting avoids brick-wall FFT bin-edge step jumps).
            let n_fft = if fs > 60_000.0 { 32_768 } else { 16_384 };
            let mag = magnitude_spectrum(steady, n_fft);
            let bin_hz = fs / (n_fft as f64);
            let bw_third = 2.0_f64.powf(1.0 / 6.0) - 2.0_f64.powf(-1.0 / 6.0);
            for (b_idx, &fc) in band_centers.iter().enumerate() {
                let lo = ((fc * 0.5 / bin_hz).floor() as usize).max(1);
                let hi = ((fc * 2.0 / bin_hz).ceil() as usize).min(mag.len() - 1);
                let mut e = 0.0;
                for (k, &m) in mag[lo..=hi].iter().enumerate() {
                    let f = ((lo + k) as f64) * bin_hz;
                    let x = (f / fc - fc / f) / bw_third;
                    let x2 = x * x;
                    let w2 = 1.0 / (1.0 + x2 * x2 * x2);
                    e += m * m * w2;
                }
                band_dbs[r_idx][b_idx] = 10.0 * e.max(1e-24).log10();
            }

            // Estimate release decay T60 from 20 ms -> 220 ms after note_off.
            let w0_a = (0.02 * fs) as usize;
            let w0_b = (0.07 * fs) as usize;
            let w1_a = (0.18 * fs) as usize;
            let w1_b = (0.24 * fs) as usize;
            let rms0 = (rel[w0_a..w0_b].iter().map(|x| x * x).sum::<f64>()
                / ((w0_b - w0_a) as f64))
                .sqrt()
                .max(1e-12);
            let rms1 = (rel[w1_a..w1_b].iter().map(|x| x * x).sum::<f64>()
                / ((w1_b - w1_a) as f64))
                .sqrt()
                .max(1e-12);
            let drop_db = (20.0 * (rms0 / rms1).log10()).max(1.0);
            let dt_win = 0.165;
            t60s[r_idx] = 60.0 * dt_win / drop_db;
        }

        let mut max_pitch_delta = 0.0_f64;
        for i in 0..3 {
            for j in (i + 1)..3 {
                let d = cents_diff(pitches[i], pitches[j]).abs();
                max_pitch_delta = max_pitch_delta.max(d);
            }
        }
        if max_pitch_delta > 0.5 {
            failures.push(format!(
                "{} pitch_delta={:.3} c ({:.3}/{:.3}/{:.3})",
                spec.name, max_pitch_delta, pitches[0], pitches[1], pitches[2]
            ));
        }

        let peak_48 = band_dbs[1]
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let mut max_band_delta = 0.0_f64;
        let mut worst_band_fc = 0.0_f64;
        for b in 0..21 {
            if band_dbs[1][b] < peak_48 - 28.0 {
                continue;
            }
            for &r_cmp in &[0usize, 2usize] {
                let delta = (band_dbs[r_cmp][b] - band_dbs[1][b]).abs();
                if delta > max_band_delta {
                    max_band_delta = delta;
                    worst_band_fc = band_centers[b];
                }
            }
        }
        if max_band_delta > 1.2 {
            failures.push(format!(
                "{} band_delta={:.2} dB at {:.0} Hz",
                spec.name, max_band_delta, worst_band_fc
            ));
        }

        let t_ref = t60s[1];
        let mut max_t60_pct = 0.0_f64;
        for &r_cmp in &[0usize, 2usize] {
            let pct = ((t60s[r_cmp] - t_ref).abs() / t_ref.max(1e-6)) * 100.0;
            max_t60_pct = max_t60_pct.max(pct);
        }
        if max_t60_pct > 8.0 {
            failures.push(format!(
                "{} t60_delta={:.2}% ({:.3}/{:.3}/{:.3})",
                spec.name, max_t60_pct, t60s[0], t60s[1], t60s[2]
            ));
        }

        eprintln!(
            "[G2] {:14} pitch_delta={:.3} c, max_band_delta={:.2} dB@{:.0}Hz, t60_delta={:.2}%",
            spec.name, max_pitch_delta, max_band_delta, worst_band_fc, max_t60_pct
        );
    }
    assert!(failures.is_empty(), "G2 failures:\n{}", failures.join("\n"));
}

// ---------------------------------------------------------------------------
// Gate G3 — Strict Passivity, Zero NaN/Inf/Subnormals & Note-Off Decay
// ---------------------------------------------------------------------------

#[test]
fn g3_strict_passivity_and_release_decay() {
    let fs = 48_000.0_f64;

    for spec in INSTRUMENTS {
        let mut inst = (spec.make)(fs as f32);
        inst.control(PhysControl::Brightness, 1.0);
        inst.control(PhysControl::Modulation, 1.0);
        inst.control(PhysControl::Breath, 1.0);
        inst.control(PhysControl::Sustain, 1.0);

        // Trigger 4-voice extreme chord at max velocity + pitch bend sweep.
        let span = spec.high_note - spec.low_note;
        let chord = [
            spec.low_note,
            spec.low_note + span / 3,
            spec.low_note + (2 * span) / 3,
            spec.high_note,
        ];
        for &n in &chord {
            inst.note_on(n, 127);
        }

        let mut peak = 0.0_f32;
        let mut sustain_sq = 0.0_f64;
        let mut sustain_cnt = 0usize;

        // 2.0 s of extreme sustained excitation with pitch-bend and stopped stress.
        let block = 1024usize;
        let stress_blocks = ((2.0 * fs) as usize) / block;
        for b in 0..stress_blocks {
            let phase = (b as f32) / (stress_blocks as f32);
            inst.control(PhysControl::PitchBend, (phase * 2.0 - 1.0) * 6.0);
            if spec.name == "willow_flute" && b == stress_blocks / 2 {
                inst.control(PhysControl::Stopped, 1.0);
            }
            let (l, r) = render_stereo(inst.as_mut(), block);
            for (&lv, &rv) in l.iter().zip(r.iter()) {
                assert!(
                    lv.is_finite() && rv.is_finite(),
                    "G3 non-finite sample in {}",
                    spec.name
                );
                assert!(
                    !lv.is_subnormal() && !rv.is_subnormal(),
                    "G3 subnormal sample in {}",
                    spec.name
                );
                peak = peak.max(lv.abs()).max(rv.abs());
                if b >= stress_blocks / 4 {
                    sustain_sq += 0.5 * (f64::from(lv) * f64::from(lv) + f64::from(rv) * f64::from(rv));
                    sustain_cnt += 1;
                }
            }
        }
        assert!(
            peak <= 1.0,
            "G3 peak exceeded 1.0 FS on {}: peak={:.4}",
            spec.name,
            peak
        );
        let sustain_rms = (sustain_sq / (sustain_cnt.max(1) as f64)).sqrt();
        assert!(
            sustain_rms > 0.01,
            "G3 sustain RMS unexpectedly quiet on {}: {:.6}",
            spec.name,
            sustain_rms
        );

        // Release all notes and verify >= 40 dB decay into the final 0.5 s of a 1.5 s tail.
        inst.all_notes_off();
        let tail_frames = (1.5 * fs) as usize;
        let (tl, tr) = render_stereo(inst.as_mut(), tail_frames);
        for (&lv, &rv) in tl.iter().zip(tr.iter()) {
            assert!(lv.is_finite() && rv.is_finite());
            assert!(!lv.is_subnormal() && !rv.is_subnormal());
            peak = peak.max(lv.abs()).max(rv.abs());
        }
        let final_start = (1.0 * fs) as usize;
        let final_rms = stereo_rms(&tl[final_start..], &tr[final_start..]);
        let decay_db = 20.0 * (sustain_rms / final_rms.max(1e-12)).log10();
        assert!(
            decay_db >= 40.0,
            "G3 FAILED release decay on {}: only {:.1} dB decay (< 40 dB)",
            spec.name,
            decay_db
        );

        eprintln!(
            "[G3] {:14} peak={:.3} FS, release_decay={:.1} dB",
            spec.name, peak, decay_db
        );
    }
}

// ---------------------------------------------------------------------------
// Gate G4 — Velocity-to-Loudness & Brightness Monotonicity
// ---------------------------------------------------------------------------

#[test]
fn g4_velocity_loudness_and_brightness_monotonicity() {
    let fs = 48_000.0_f64;
    let velocities: [u8; 5] = [20, 45, 70, 95, 120];

    let mut failures = Vec::new();
    for spec in INSTRUMENTS {
        let mut inst_ok = true;
        for &note in &spec.g4_notes {
            let mut prev_rms = -1.0_f64;
            let mut prev_cent = -1.0_f64;

            for &vel in &velocities {
                let mut inst = (spec.make)(fs as f32);
                inst.note_on(note, vel);
                let total = (0.45 * fs) as usize;
                let (l, r) = render_stereo(inst.as_mut(), total);
                let skip = (0.14 * fs) as usize;
                let rms = stereo_rms(&l[skip..], &r[skip..]);
                let mono: Vec<f64> = l[skip..]
                    .iter()
                    .zip(r[skip..].iter())
                    .map(|(&lv, &rv)| 0.5 * (f64::from(lv) + f64::from(rv)))
                    .collect();
                let cent = spectral_centroid(&mono, fs);

                if rms <= prev_rms {
                    inst_ok = false;
                    failures.push(format!(
                        "{} MIDI {} vel {}: RMS {:.5} <= {:.5}",
                        spec.name, note, vel, rms, prev_rms
                    ));
                }
                if cent <= prev_cent {
                    inst_ok = false;
                    failures.push(format!(
                        "{} MIDI {} vel {}: centroid {:.1} <= {:.1}",
                        spec.name, note, vel, cent, prev_cent
                    ));
                }
                prev_rms = rms;
                prev_cent = cent;
            }
        }
        eprintln!("[G4] {:14} ok={}", spec.name, inst_ok);
    }
    assert!(failures.is_empty(), "G4 failures:\n{}", failures.join("\n"));
}

// ---------------------------------------------------------------------------
// Gate G7 — Alias-Free Nonlinearity Check (48 kHz vs 96 kHz Inter-Partial Floor)
// ---------------------------------------------------------------------------

#[test]
fn g7_alias_free_forte_nonlinearity() {
    let cases: &[(&str, fn(f32) -> Box<dyn PhysInstrument>, u8)] = &[
        ("concert_flute", |fs| Box::new(ConcertFlute::new(fs)), 74), // D5
        ("willow_flute", |fs| Box::new(WillowFlute::new(fs)), 74),   // D5
        ("saxophone", |fs| Box::new(Saxophone::new(fs)), 62),        // D4
        ("trumpet", |fs| Box::new(trumpet(fs)), 67),                 // G4
    ];

    let mut g7_failures = Vec::new();
    for &(name, make, note) in cases {
        let f0 = midi_to_hz(note);
        let mut inst48 = make(48_000.0);
        inst48.control(PhysControl::Brightness, 0.85);
        inst48.note_on(note, 120);
        let sig48 = render_mono(inst48.as_mut(), 24_000);
        let steady48 = &sig48[7_600..];
        let n_fft = 16_384usize;
        let mag48 = magnitude_spectrum(steady48, n_fft);
        let bin_hz = 48_000.0 / (n_fft as f64);

        let (f_actual, _) = measure_pitch_near(steady48, 48_000.0, f0);
        let strong_peak = mag48.iter().copied().fold(0.0_f64, f64::max);
        assert!(strong_peak > 1e-3, "G7 {} silent", name);

        let lo_bin = (4_000.0 / bin_hz).ceil() as usize;
        let hi_bin = (12_000.0 / bin_hz).floor() as usize;
        let mut max_spurious = 0.0_f64;
        let mut worst_hz = 0.0_f64;
        for k in lo_bin..=hi_bin {
            let f = (k as f64) * bin_hz;
            let nearest_n = (f / f_actual).round().max(1.0);
            let dist = (f - nearest_n * f_actual).abs();
            if dist > 40.0 && mag48[k] > max_spurious {
                max_spurious = mag48[k];
                worst_hz = f;
            }
        }
        let sfnr_db = 20.0 * (strong_peak / max_spurious.max(1e-18)).log10();
        if sfnr_db < 35.0 {
            g7_failures.push(format!(
                "{} sfnr={:.1} dB at {:.0} Hz (< 35 dB)",
                name, sfnr_db, worst_hz
            ));
        }

        let mut inst96 = make(96_000.0);
        inst96.control(PhysControl::Brightness, 0.85);
        inst96.note_on(note, 120);
        let sig96 = render_mono(inst96.as_mut(), 48_000);
        let (f96, _) = measure_pitch_near(&sig96[15_200..], 96_000.0, f0);
        let pdelta = cents_diff(f_actual, f96).abs();
        if pdelta > 0.5 {
            g7_failures.push(format!(
                "{} 48k vs 96k pitch delta={:.3} c ({:.3} vs {:.3})",
                name, pdelta, f_actual, f96
            ));
        }

        eprintln!(
            "[G7] {:14} forte alias_floor=-{:.1} dB@{:.0}Hz, 48/96_delta={:.3} c",
            name, sfnr_db, worst_hz, pdelta
        );
    }
    assert!(g7_failures.is_empty(), "G7 failures:\n{}", g7_failures.join("\n"));
}

// ---------------------------------------------------------------------------
// Gate G8 — Fast Clean Onset (15-110 ms Across 100% of Compass) +
//           Willow Flute Overblowing (>= 4 Harmonics) & Stopped Octave Drop +
//           Clarinet Odd-Harmonic vs Saxophone Full-Harmonic Character
// ---------------------------------------------------------------------------

#[test]
fn g8_full_compass_onset_and_willow_flute_overblowing() {
    let fs = 48_000.0_f64;

    // 1. Check onset time (15..=110 ms) across 100% of every instrument's playable compass!
    let mut g8_failures = Vec::new();
    for spec in INSTRUMENTS {
        let mut min_ms = f64::INFINITY;
        let mut max_ms = 0.0_f64;
        let mut worst_note = spec.low_note;

        let mut notes: Vec<u8> = (spec.low_note..=spec.high_note).step_by(2).collect();
        if *notes.last().unwrap() != spec.high_note {
            notes.push(spec.high_note);
        }

        for &note in &notes {
            let mut inst = (spec.make)(fs as f32);
            inst.note_on(note, 90);
            let sig = render_mono(inst.as_mut(), (0.28 * fs) as usize);
            let (onset_ms, steady_rms) = measure_onset_ms(&sig, fs);
            if steady_rms <= 0.005 {
                g8_failures.push(format!("{} MIDI {} failed to sustain (rms={:.6})", spec.name, note, steady_rms));
                continue;
            }
            if !(15.0..=110.0).contains(&onset_ms) {
                g8_failures.push(format!("{} MIDI {} onset={:.1} ms", spec.name, note, onset_ms));
            }
            min_ms = min_ms.min(onset_ms);
            if onset_ms > max_ms {
                max_ms = onset_ms;
                worst_note = note;
            }
        }
        eprintln!(
            "[G8] {:14} onset range = {:.1}..{:.1} ms across {} notes (slowest MIDI {})",
            spec.name,
            min_ms,
            max_ms,
            notes.len(),
            worst_note
        );
    }

    // 2. Willow Flute (Pajupilli) breath sweep overblowing across >= 4 distinct harmonics!
    {
        let mut wf = WillowFlute::new(fs as f32);
        let tube_note = 62u8; // D4 = 293.665 Hz
        let f0 = midi_to_hz(tube_note);
        wf.control(PhysControl::Stopped, 0.0);
        wf.control(PhysControl::Breath, 0.08);
        wf.note_on(tube_note, 100);

        let breath_steps = [0.08_f32, 0.28, 0.48, 0.66, 0.84, 0.98];
        let mut hit_harmonics: Vec<usize> = Vec::new();
        for &b in &breath_steps {
            wf.control(PhysControl::Breath, b);
            let sig = render_mono(&mut wf, (0.36 * fs) as usize);
            let (dom_hz, amp) = measure_dominant_pitch(&sig[(0.12 * fs) as usize..], fs, 120.0, 4000.0);
            assert!(amp > 5e-4, "WillowFlute silent at breath={:.2}", b);
            let ratio = dom_hz / f0;
            let nearest = ratio.round() as usize;
            let err_c = cents_diff(dom_hz, (nearest as f64) * f0).abs();
            eprintln!(
                "[G8-Pajupilli] breath={:.2} -> {:.1} Hz (ratio={:.3}, harmonic {}, err={:.1} c)",
                b, dom_hz, ratio, nearest, err_c
            );
            if nearest >= 1 && err_c <= 20.0 && !hit_harmonics.contains(&nearest) {
                hit_harmonics.push(nearest);
            }
        }
        assert!(
            hit_harmonics.len() >= 4,
            "G8 FAILED: WillowFlute breath sweep only overblew across {} harmonics ({:?}), need >= 4",
            hit_harmonics.len(),
            hit_harmonics
        );
    }

    // 3. Willow Flute (Pajupilli) stopped end drops pitch by 1 octave (odd harmonics)!
    {
        let mut wf = WillowFlute::new(fs as f32);
        let tube_note = 62u8; // D4 = 293.665 Hz
        let f_open_target = midi_to_hz(tube_note);
        let f_stop_target = 0.5 * f_open_target; // D3 = 146.832 Hz

        wf.control(PhysControl::Stopped, 0.0);
        wf.note_on(tube_note, 96);
        let open_sig = render_mono(&mut wf, (0.45 * fs) as usize);
        let (f_open, _) = measure_dominant_pitch(&open_sig[(0.14 * fs) as usize..], fs, 100.0, 2000.0);
        assert!(
            cents_diff(f_open, f_open_target).abs() <= 2.5,
            "WillowFlute open D4 pitch off: {:.2} vs {:.2}",
            f_open,
            f_open_target
        );

        // Engage distal finger-stop: pitch drops cleanly by one octave to D3!
        wf.control(PhysControl::Stopped, 1.0);
        let stop_sig = render_mono(&mut wf, (0.55 * fs) as usize);
        let (f_stop, _) = measure_dominant_pitch(&stop_sig[(0.20 * fs) as usize..], fs, 90.0, 2000.0);
        let drop_cents = cents_diff(f_stop, f_open);
        assert!(
            (drop_cents + 1200.0).abs() <= 3.0,
            "G8 FAILED: WillowFlute stopped octave drop was {:.2} cents (expected -1200 +/- 3 c, f_open={:.2}, f_stop={:.2})",
            drop_cents,
            f_open,
            f_stop
        );

        // Verify odd-harmonic dominance on stopped bore (3rd harmonic >> 2nd harmonic).
        let mag = magnitude_spectrum(&stop_sig[(0.20 * fs) as usize..], 16_384);
        let bin_hz = fs / 16_384.0;
        let peak_around = |freq: f64| -> f64 {
            let c = (freq / bin_hz).round() as usize;
            mag[c.saturating_sub(3)..=(c + 3).min(mag.len() - 1)]
                .iter()
                .copied()
                .fold(0.0_f64, f64::max)
        };
        let h2 = peak_around(2.0 * f_stop_target);
        let h3 = peak_around(3.0 * f_stop_target);
        assert!(
            h3 > h2 * 2.0,
            "G8 FAILED: Stopped WillowFlute should favor odd harmonics (h3={:.5} vs h2={:.5})",
            h3,
            h2
        );
        eprintln!(
            "[G8-Pajupilli] open={:.2} Hz -> stopped={:.2} Hz ({:.2} cents), h3/h2={:.1} dB",
            f_open,
            f_stop,
            drop_cents,
            20.0 * (h3 / h2.max(1e-12)).log10()
        );
    }

    // 4. Cylindrical Clarinet (odd-harmonic chalumeau) vs Conical Saxophone (full harmonic)!
    {
        let note = 57u8; // A3 = 220 Hz
        let f0 = midi_to_hz(note);
        let bin_hz = fs / 16_384.0;

        let mut cl = Clarinet::new(fs as f32);
        cl.note_on(note, 90);
        let cl_sig = render_mono(&mut cl, (0.45 * fs) as usize);
        let cl_mag = magnitude_spectrum(&cl_sig[(0.14 * fs) as usize..], 16_384);

        let mut sx = Saxophone::new(fs as f32);
        sx.note_on(note, 90);
        let sx_sig = render_mono(&mut sx, (0.45 * fs) as usize);
        let sx_mag = magnitude_spectrum(&sx_sig[(0.14 * fs) as usize..], 16_384);

        let harmonic_amp = |mag: &[f64], n: usize| -> f64 {
            let c = ((n as f64) * f0 / bin_hz).round() as usize;
            mag[c.saturating_sub(3)..=(c + 3).min(mag.len() - 1)]
                .iter()
                .copied()
                .fold(0.0_f64, f64::max)
        };
        let cl_h2 = harmonic_amp(&cl_mag, 2);
        let cl_h3 = harmonic_amp(&cl_mag, 3);
        let sx_h1 = harmonic_amp(&sx_mag, 1);
        let sx_h2 = harmonic_amp(&sx_mag, 2);
        assert!(
            cl_h3 > cl_h2 * 2.5,
            "Clarinet chalumeau should be strongly odd-harmonic (h3={:.5} vs h2={:.5})",
            cl_h3,
            cl_h2
        );
        assert!(
            sx_h2 > sx_h1 * 0.25,
            "Conical Saxophone should exhibit strong 2nd harmonic (h2={:.5} vs h1={:.5})",
            sx_h2,
            sx_h1
        );
    }
    assert!(g8_failures.is_empty(), "G8 onset failures:\n{}", g8_failures.join("\n"));
}

// ---------------------------------------------------------------------------
// Gate G10 — RT Zero-Alloc (GlobalAlloc) & Bit-Identical Chunk Invariance
// ---------------------------------------------------------------------------

#[test]
fn g10_rt_zero_alloc_and_chunk_invariance() {
    let fs = 48_000.0_f32;

    // 1. Pre-allocate all 10 instruments and scratch buffers outside the RT region.
    let mut insts: Vec<Box<dyn PhysInstrument>> = INSTRUMENTS.iter().map(|s| (s.make)(fs)).collect();
    // Also exercise BrassInstrument::new directly to verify BrassKind API.
    let mut extra_brass = BrassInstrument::new(BrassKind::Trumpet, fs);
    let mut buf_l = vec![0.0_f32; 256];
    let mut buf_r = vec![0.0_f32; 256];

    ALLOCS.store(0, Ordering::SeqCst);
    DEALLOCS.store(0, Ordering::SeqCst);
    TRACKING_THIS_THREAD.with(|c| c.set(true));
    TRACKING.store(true, Ordering::SeqCst);

    let mut sink = 0.0_f32;
    for (idx, inst) in insts.iter_mut().enumerate() {
        let spec = &INSTRUMENTS[idx];
        inst.control(PhysControl::Volume, 0.9);
        inst.control(PhysControl::Modulation, 0.35);
        inst.control(PhysControl::PitchBend, 1.25);
        inst.control(PhysControl::Brightness, 0.7);
        inst.control(PhysControl::Breath, 0.65);
        inst.control(PhysControl::Stopped, 0.5);
        inst.control(PhysControl::Soft, 0.2);
        inst.control(PhysControl::Sustain, 1.0);
        inst.note_on(spec.mid_note, 100);
        inst.render(&mut buf_l, &mut buf_r);
        inst.control(PhysControl::Sustain, 0.0);
        inst.note_off(spec.mid_note);
        inst.render(&mut buf_l, &mut buf_r);
        inst.all_notes_off();
        let _ = inst.is_active();
        sink += buf_l[128] + buf_r[128];
    }
    extra_brass.note_on(67, 95);
    extra_brass.render(&mut buf_l, &mut buf_r);
    extra_brass.all_notes_off();
    sink += buf_l[64];

    TRACKING.store(false, Ordering::SeqCst);
    TRACKING_THIS_THREAD.with(|c| c.set(false));
    let allocs = ALLOCS.load(Ordering::SeqCst);
    let deallocs = DEALLOCS.load(Ordering::SeqCst);

    assert!(sink.is_finite());
    assert_eq!(allocs, 0, "G10 FAILED: detected {} allocations on RT hot path", allocs);
    assert_eq!(deallocs, 0, "G10 FAILED: detected {} deallocations on RT hot path", deallocs);

    // 2. Bit-identical chunk-size invariance across [1, 17, 64, 256, 512].
    let chunk_sizes = [1usize, 17, 64, 256, 512];
    let total_frames = 2048usize;
    let release_at = 1200usize;

    for spec in INSTRUMENTS {
        let mut ref_l = Vec::new();
        let mut ref_r = Vec::new();

        for &chunk in &chunk_sizes {
            let mut inst = (spec.make)(fs);
            inst.control(PhysControl::Modulation, 0.3);
            inst.control(PhysControl::PitchBend, 0.75);
            inst.note_on(spec.mid_note, 96);

            let mut out_l = vec![0.0_f32; total_frames];
            let mut out_r = vec![0.0_f32; total_frames];
            let mut pos = 0usize;
            let mut released = false;
            while pos < total_frames {
                let mut end = (pos + chunk).min(total_frames);
                if !released && pos < release_at && end > release_at {
                    end = release_at;
                }
                inst.render(&mut out_l[pos..end], &mut out_r[pos..end]);
                pos = end;
                if !released && pos >= release_at {
                    inst.note_off(spec.mid_note);
                    released = true;
                }
            }

            if ref_l.is_empty() {
                ref_l = out_l;
                ref_r = out_r;
            } else {
                for i in 0..total_frames {
                    assert_eq!(
                        out_l[i].to_bits(),
                        ref_l[i].to_bits(),
                        "G10 chunk invariance FAILED on {} L at sample {} (chunk={})",
                        spec.name,
                        i,
                        chunk
                    );
                    assert_eq!(
                        out_r[i].to_bits(),
                        ref_r[i].to_bits(),
                        "G10 chunk invariance FAILED on {} R at sample {} (chunk={})",
                        spec.name,
                        i,
                        chunk
                    );
                }
            }
        }
    }
    eprintln!("[G10] 0 allocs / 0 deallocs and bit-identical across chunks [1, 17, 64, 256, 512] on all 10 instruments");
}

// ===========================================================================
// Reed and brass character: crescendo pitch, brightness sweeps, radiation
// ===========================================================================

/// The audition's held G4 crescendo (`05_brass_fanfare`): pp v40 note, Breath
/// 0.22 -> 1.0 and Brightness 0.25 -> 1.0 ramped at 100 steps/s over 0.4..4.5 s.
/// Returns the mono signal and the frame the note started on.
fn trumpet_crescendo(fs: f64) -> Vec<f64> {
    let mut inst = trumpet(fs as f32);
    inst.control(PhysControl::Breath, 0.22);
    inst.control(PhysControl::Brightness, 0.25);
    let step = (fs * 0.01).round() as usize;
    let total = (4.8 * fs) as usize;
    let mut out = Vec::with_capacity(total);
    let mut frame = 0usize;
    while frame < total {
        let t = frame as f64 / fs;
        if frame == (0.1 * fs).round() as usize {
            inst.note_on(67, 40);
        }
        if (0.4..=4.5).contains(&t) {
            let x = ((t - 0.4) / 4.1) as f32;
            inst.control(PhysControl::Breath, 0.22 + 0.78 * x);
            inst.control(PhysControl::Brightness, 0.25 + 0.75 * x);
        }
        out.extend(render_mono(&mut inst, step));
        frame += step;
    }
    out
}

/// A held G4 crescendo from pp to ff must not drag the pitch with the lip pull.
#[test]
fn trumpet_crescendo_holds_pitch_within_eight_cents() {
    let fs = 48_000.0;
    let sig = trumpet_crescendo(fs);
    let target = midi_to_hz(67);
    let win = 16_384usize;
    let mut worst = 0.0f64;
    let mut t = 0.5;
    while t + 0.35 < 4.7 {
        let s = (t * fs) as usize;
        let (f, _) = measure_pitch_near(&sig[s..s + win], fs, target);
        worst = worst.max(cents_diff(f, target).abs());
        t += 0.25;
    }
    assert!(worst <= 8.0, "crescendo pitch drift {worst:.1} cents");
}

/// Sweeping Brightness retunes the bore: it must leave no step in the
/// waveform beyond what a fixed brightness already shows.
#[test]
fn brass_brightness_sweep_does_not_click() {
    let fs = 48_000.0;
    let sharpest = |sweep: bool, fixed: f32| {
        let mut inst = trumpet(fs as f32);
        inst.control(PhysControl::Brightness, if sweep { 0.0 } else { fixed });
        inst.note_on(67, 90);
        let mut out = render_mono(&mut inst, (0.4 * fs) as usize);
        for i in 0..100 {
            if sweep {
                inst.control(PhysControl::Brightness, i as f32 / 99.0);
            }
            out.extend(render_mono(&mut inst, (0.01 * fs) as usize));
        }
        let from = (0.4 * fs) as usize;
        let rms = (out[from..].iter().map(|x| x * x).sum::<f64>() / (out.len() - from) as f64).sqrt();
        let step = out[from..].windows(3).map(|w| (w[2] - 2.0 * w[1] + w[0]).abs()).fold(0.0, f64::max);
        step / rms
    };
    let reference = sharpest(false, 0.0).max(sharpest(false, 1.0));
    let swept = sharpest(true, 0.0);
    assert!(swept <= 1.25 * reference, "sweep curvature {swept:.3} vs fixed {reference:.3}");
}

/// Share of the spectral power (to 16 kHz) that falls in `[lo, hi)` Hz.
fn band_share(signal: &[f64], fs: f64, lo: f64, hi: f64) -> f64 {
    let n_fft = 16_384usize;
    let mag = magnitude_spectrum(signal, n_fft);
    let bin_hz = fs / n_fft as f64;
    let (mut band, mut total) = (0.0, 0.0);
    for (k, m) in mag.iter().enumerate().skip(1) {
        let f = k as f64 * bin_hz;
        if f > 16_000.0 {
            break;
        }
        total += m * m;
        if f >= lo && f < hi {
            band += m * m;
        }
    }
    band / total.max(1e-30)
}

fn held_note(inst: &mut dyn PhysInstrument, note: u8, vel: u8, secs: f64, fs: f64) -> Vec<f64> {
    inst.note_on(note, vel);
    render_mono(inst, (secs * fs) as usize)
}

/// The steady 16384-sample window of a note held at velocity 90.
fn steady_window(kind: PhysicalKind, note: u8) -> Vec<f64> {
    let fs = 48_000.0;
    let mut inst = kind.build(fs as f32);
    let sig = held_note(&mut *inst, note, 90, 0.9, fs);
    sig[(0.4 * fs) as usize..(0.4 * fs) as usize + 16_384].to_vec()
}

#[test]
fn oboe_projects_the_double_reed_band_far_more_than_the_clarinet() {
    let fs = 48_000.0;
    let oboe = band_share(&steady_window(PhysicalKind::Oboe, 80), fs, 1500.0, 3500.0);
    let clarinet = band_share(&steady_window(PhysicalKind::Clarinet, 77), fs, 1500.0, 3500.0);
    assert!(oboe > 0.2 && oboe > 2.5 * clarinet, "oboe {oboe:.3} vs clarinet {clarinet:.3} in 1.5-3.5 kHz");
}

#[test]
fn clarinet_chalumeau_is_far_richer_in_harmonics_than_the_clarion() {
    let fs = 48_000.0;
    let ratio = |note: u8| spectral_centroid(&steady_window(PhysicalKind::Clarinet, note), fs) / midi_to_hz(note);
    let (chalumeau, clarion) = (ratio(54), ratio(77));
    assert!(chalumeau > 1.8 * clarion, "centroid / f0: chalumeau {chalumeau:.2}, clarion {clarion:.2}");
}

#[test]
fn saxophone_carries_an_upper_mid_formant_the_clarinet_lacks() {
    let fs = 48_000.0;
    let sax = band_share(&steady_window(PhysicalKind::Saxophone, 62), fs, 900.0, 2500.0);
    let clarinet = band_share(&steady_window(PhysicalKind::Clarinet, 62), fs, 900.0, 2500.0);
    assert!(sax > 0.1 && sax > 1.5 * clarinet, "sax {sax:.3} vs clarinet {clarinet:.3} in 0.9-2.5 kHz");
}

#[test]
fn bassoon_speaks_quickly_in_its_low_register() {
    let fs = 48_000.0;
    for note in [34u8, 43] {
        let mut inst = PhysicalKind::Bassoon.build(fs as f32);
        let sig = held_note(&mut *inst, note, 92, 0.6, fs);
        let (ms, _) = measure_onset_ms(&sig, fs);
        assert!(ms <= 60.0, "bassoon note {note} onset {ms:.1} ms");
    }
}

#[test]
fn horn_radiates_darker_than_trumpet_and_tuba_is_all_low_body() {
    let fs = 48_000.0;
    let above = |kind, note| band_share(&steady_window(kind, note), fs, 1500.0, 16_000.0);
    let (trumpet, horn) = (above(PhysicalKind::Trumpet, 73), above(PhysicalKind::FrenchHorn, 73));
    assert!(horn < 0.5 * trumpet, "above 1.5 kHz: horn {horn:.3}, trumpet {trumpet:.3}");
    let tuba = band_share(&steady_window(PhysicalKind::Tuba, 39), fs, 0.0, 500.0);
    assert!(tuba > 0.95, "tuba low-body share {tuba:.3}");
}

// ---------------------------------------------------------------------------
// v3 reeds: living sustain, differing attacks, saxophone body, oboe edge
// ---------------------------------------------------------------------------

/// Harmonic 1..=10 levels (dB) of each 50 ms-hop frame of `sig` between `t0` and `t1` seconds,
/// each read as the strongest bin within 2.5 % of the nominal harmonic of `f0`.
fn v3_reed_harmonic_frames(sig: &[f64], fs: f64, f0: f64, t0: f64, t1: f64) -> Vec<[f64; 10]> {
    let win = ((0.05 * fs) as usize).max((4.0 * fs / f0) as usize);
    let n_fft = 32_768usize;
    let hop = (0.05 * fs) as usize;
    let mut frames = Vec::new();
    let mut pos = (t0 * fs) as usize;
    while pos + win <= ((t1 * fs) as usize).min(sig.len()) {
        let mag = magnitude_spectrum(&sig[pos..pos + win], n_fft);
        let bin_hz = fs / n_fft as f64;
        let mut row = [0.0; 10];
        for (h, slot) in row.iter_mut().enumerate() {
            let centre = f0 * (h + 1) as f64;
            let lo = (centre * 0.975 / bin_hz) as usize;
            let hi = ((centre * 1.025 / bin_hz) as usize + 1).min(mag.len() - 1);
            let peak = mag[lo..=hi].iter().fold(0.0_f64, |a, &b| a.max(b));
            *slot = 20.0 * peak.max(1e-9).log10();
        }
        frames.push(row);
        pos += hop;
    }
    frames
}

/// Mean over harmonics 1..=10 of the standard deviation (dB) across frames.
fn v3_reed_harmonic_motion(frames: &[[f64; 10]]) -> f64 {
    let n = frames.len() as f64;
    let mut total = 0.0;
    for h in 0..10 {
        let mean = frames.iter().map(|f| f[h]).sum::<f64>() / n;
        total += (frames.iter().map(|f| (f[h] - mean).powi(2)).sum::<f64>() / n).sqrt();
    }
    total / 10.0
}

/// Pitch (cents re `f0`) of each 100 ms-hop frame between `t0` and `t1`, from harmonics 1 and 3 (clarinets have no even ones).
fn v3_reed_pitch_track(sig: &[f64], fs: f64, f0: f64, t0: f64, t1: f64) -> Vec<f64> {
    let win = ((0.1 * fs) as usize).max((6.0 * fs / f0) as usize);
    let n_fft = 65_536usize;
    let hop = (0.1 * fs) as usize;
    let mut out = Vec::new();
    let mut pos = (t0 * fs) as usize;
    while pos + win <= ((t1 * fs) as usize).min(sig.len()) {
        let mag = magnitude_spectrum(&sig[pos..pos + win], n_fft);
        let bin_hz = fs / n_fft as f64;
        let mut cents = 0.0;
        for h in [1usize, 3] {
            let centre = f0 * h as f64;
            let lo = (centre * 0.97 / bin_hz) as usize;
            let hi = (centre * 1.03 / bin_hz) as usize + 1;
            let mut k = lo;
            for i in lo..=hi {
                if mag[i] > mag[k] {
                    k = i;
                }
            }
            cents += cents_diff(parabolic_bin(&mag, k) * bin_hz / h as f64, f0);
        }
        out.push(cents / 2.0);
        pos += hop;
    }
    out
}

/// Mean absolute dB difference between the 10-harmonic spectra of `a` and `b` (windows from `t0`).
fn v3_reed_spectral_gap(a: &[f64], b: &[f64], fs: f64, f0: f64, t0: f64, t1: f64) -> f64 {
    let fa = v3_reed_harmonic_frames(a, fs, f0, t0, t1);
    let fb = v3_reed_harmonic_frames(b, fs, f0, t0, t1);
    let n = fa.len().min(fb.len()).max(1);
    let mut sum = 0.0;
    for i in 0..fa.len().min(fb.len()) {
        sum += (0..10).map(|h| (fa[i][h] - fb[i][h]).abs()).sum::<f64>() / 10.0;
    }
    sum / n as f64
}

/// `count` identical tongued notes, 0.6 s on and 0.3 s off, each returned as its own slice.
fn v3_reed_repeated_notes(inst: &mut dyn PhysInstrument, note: u8, count: usize, fs: f64) -> Vec<Vec<f64>> {
    (0..count)
        .map(|_| {
            inst.note_on(note, 84);
            let mut sig = render_mono(inst, (0.6 * fs) as usize);
            inst.note_off(note);
            sig.extend(render_mono(inst, (0.3 * fs) as usize));
            sig
        })
        .collect()
}

/// Mean pairwise spectral gap over the first 0.5 s of consecutive tongued notes.
fn v3_reed_attack_gap(inst: &mut dyn PhysInstrument, note: u8, fs: f64) -> f64 {
    let notes = v3_reed_repeated_notes(inst, note, 4, fs);
    let f0 = midi_to_hz(note);
    let gaps: Vec<f64> = (1..4).map(|i| v3_reed_spectral_gap(&notes[0], &notes[i], fs, f0, 0.0, 0.5)).collect();
    gaps.iter().sum::<f64>() / gaps.len() as f64
}

/// One held-note case per reed: a clarion clarinet, a mid saxophone, an upper oboe, a low bassoon.
const V3_REED_CASES: [(PhysicalKind, u8); 4] = [
    (PhysicalKind::Clarinet, 76),
    (PhysicalKind::Saxophone, 62),
    (PhysicalKind::Oboe, 74),
    (PhysicalKind::Bassoon, 50),
];

/// Energy ratio (dB) of the odd to the even harmonics 1..=10 over all frames.
fn v3_reed_odd_even_db(frames: &[[f64; 10]]) -> f64 {
    let level = |h: usize| frames.iter().map(|f| 10.0_f64.powf(f[h] / 10.0)).sum::<f64>();
    let odd: f64 = (0..10).step_by(2).map(level).sum();
    let even: f64 = (1..10).step_by(2).map(level).sum();
    10.0 * (odd / even).log10()
}

fn v3_reed_with_variation(kind: PhysicalKind, fs: f64, variation: u64) -> Box<dyn PhysInstrument> {
    match kind {
        PhysicalKind::Clarinet => Box::new(Clarinet::with_variation(fs as f32, variation)),
        PhysicalKind::Saxophone => Box::new(Saxophone::with_variation(fs as f32, variation)),
        PhysicalKind::Oboe => Box::new(Oboe::with_variation(fs as f32, variation)),
        _ => Box::new(Bassoon::with_variation(fs as f32, variation)),
    }
}

#[test]
fn v3_reeds_sustain_keeps_moving_in_tune() {
    let fs = 48_000.0;
    for (kind, note) in V3_REED_CASES {
        let f0 = midi_to_hz(note);
        let mut inst = kind.build(fs as f32);
        let sig = held_note(&mut *inst, note, 80, 3.0, fs);
        // v2 held these notes at 0.06-0.16 dB of harmonic movement.
        let motion = v3_reed_harmonic_motion(&v3_reed_harmonic_frames(&sig, fs, f0, 0.5, 2.5));
        assert!(motion > 0.25, "{kind:?} {note}: harmonics move only {motion:.2} dB over a held note");
        let track = v3_reed_pitch_track(&sig, fs, f0, 0.3, 2.9);
        let (lo, hi) = track.iter().fold((f64::MAX, f64::MIN), |(l, h), &c| (l.min(c), h.max(c)));
        assert!(hi - lo < 7.0, "{kind:?} {note}: pitch wanders {:.1} cents", hi - lo);
    }
}

#[test]
fn v3_reed_repeated_attacks_differ() {
    let fs = 48_000.0;
    for (kind, note) in V3_REED_CASES {
        let mut inst = kind.build(fs as f32);
        // v2 repeated the same tongued note to within 0.13-0.23 dB.
        let gap = v3_reed_attack_gap(&mut *inst, note, fs);
        assert!(gap > 0.4, "{kind:?} {note}: tongued repeats differ by only {gap:.2} dB");
    }
}

#[test]
fn v3_reed_variations_are_distinct_instruments_that_stay_in_tune_and_level() {
    let fs = 48_000.0;
    for (kind, note) in V3_REED_CASES {
        let hz = midi_to_hz(note);
        let render = |variation: u64| {
            let mut inst = v3_reed_with_variation(kind, fs, variation);
            held_note(&mut *inst, note, 90, 0.5, fs)
        };
        let reference = render(0);
        let rms = |x: &[f64]| (x[(0.2 * fs) as usize..].iter().map(|v| v * v).sum::<f64>() / x.len() as f64).sqrt();
        for variation in 1..4 {
            let sig = render(variation);
            let (pitch, _) = measure_pitch_near(&sig[(0.14 * fs) as usize..], fs, hz);
            assert!(cents_diff(pitch, hz).abs() < 2.0, "{kind:?} {note} variation {variation}: {:+.2} c", cents_diff(pitch, hz));
            let db = 20.0 * (rms(&sig) / rms(&reference)).log10();
            assert!(db.abs() < 1.5, "{kind:?} variation {variation} is {db:+.1} dB from the reference");
            let gap = v3_reed_spectral_gap(&reference, &sig, fs, hz, 0.1, 0.5);
            assert!(gap > 0.2, "{kind:?} variation {variation} is a clone of the reference ({gap:.2} dB)");
        }
    }
}

#[test]
fn v3_saxophone_has_a_broad_throaty_body_without_a_square_edge() {
    let fs = 48_000.0;
    let mut inst = PhysicalKind::Saxophone.build(fs as f32);
    let sig = held_note(&mut *inst, 74, 80, 2.5, fs);
    // v2: 14 % of the power in 600-1500 Hz and 7.0 dB more odd than even harmonics.
    let body = band_share(&sig[(1.0 * fs) as usize..(1.0 * fs) as usize + 16_384], fs, 600.0, 1500.0);
    assert!(body > 0.25, "600-1500 Hz body share {body:.3}");
    let odd_even = v3_reed_odd_even_db(&v3_reed_harmonic_frames(&sig, fs, midi_to_hz(74), 0.5, 2.4));
    assert!(odd_even < 4.0, "odd/even harmonic energy {odd_even:.1} dB");
}

#[test]
fn v3_oboe_high_register_is_less_abrasive() {
    let fs = 48_000.0;
    let share = |note: u8| band_share(&steady_window(PhysicalKind::Oboe, note), fs, 4000.0, 8000.0);
    // v2: 0.36 % of the power above 4 kHz at D5.
    assert!(share(74) < 0.0025, "oboe D5 above 4 kHz: {:.4}", share(74));
}

// ===========================================================================
// v3 brass: a living player, wave steepening, airy lip onsets, individual instruments
// ===========================================================================

const V3_BRASS_CASES: [(BrassKind, u8); 4] = [
    (BrassKind::Trumpet, 67),
    (BrassKind::FrenchHorn, 60),
    (BrassKind::Trombone, 48),
    (BrassKind::Tuba, 41),
];

/// Levels (dB) of harmonics `1..=count` of `f0` in one frame (peak within 1.5 % of each).
fn v3_brass_harmonics_db(frame: &[f64], fs: f64, f0: f64, count: usize) -> Vec<f64> {
    let n_fft = 8192usize;
    let mag = magnitude_spectrum(frame, n_fft);
    let bin_hz = fs / n_fft as f64;
    (1..=count)
        .map(|k| {
            let centre = k as f64 * f0 / bin_hz;
            let (lo, hi) = (((centre * 0.985).floor() as usize).max(1), ((centre * 1.015).ceil() as usize).min(mag.len() - 1));
            20.0 * mag[lo..=hi].iter().cloned().fold(0.0, f64::max).max(1e-9).log10()
        })
        .collect()
}

/// Mean over harmonics 1..=10 of the standard deviation (dB) of their level across 85 ms
/// frames taken every 50 ms from 0.5 s to 2.5 s.
fn v3_brass_harmonic_motion_db(sig: &[f64], fs: f64, f0: f64) -> f64 {
    let frame = 4096usize;
    let mut series: Vec<Vec<f64>> = Vec::new();
    let mut start = (0.5 * fs) as usize;
    while start + frame <= (2.5 * fs) as usize {
        series.push(v3_brass_harmonics_db(&sig[start..start + frame], fs, f0, 10));
        start += (0.05 * fs) as usize;
    }
    let n = series.len() as f64;
    (0..10)
        .map(|h| {
            let mean = series.iter().map(|s| s[h]).sum::<f64>() / n;
            (series.iter().map(|s| (s[h] - mean).powi(2)).sum::<f64>() / n).sqrt()
        })
        .sum::<f64>()
        / 10.0
}

#[test]
fn v3_brass_sustain_keeps_moving_in_tune() {
    let fs = 48_000.0;
    for (kind, note) in V3_BRASS_CASES {
        let f0 = midi_to_hz(note);
        let mut inst = BrassInstrument::new(kind, fs as f32);
        let sig = held_note(&mut inst, note, 80, 3.0, fs);
        // v2 held notes froze: 0.08-0.14 dB of harmonic motion.
        let motion = v3_brass_harmonic_motion_db(&sig, fs, f0);
        assert!(motion > 0.35, "{kind:?}: harmonics move only {motion:.2} dB over a held note");
        let mut t = 0.5;
        while t + 0.35 < 2.9 {
            let s = (t * fs) as usize;
            let (f, _) = measure_pitch_near(&sig[s..s + 16_384], fs, f0);
            let cents = cents_diff(f, f0);
            assert!(cents.abs() < 2.5, "{kind:?} at {t:.2} s: {cents:+.1} cents");
            t += 0.25;
        }
    }
}

/// RMS difference (dB) of harmonics 1..=8 in four 50 ms frames of the first 0.2 s, averaged
/// over every pair of four consecutive tongued notes.
fn v3_brass_attack_gap_db(inst: &mut dyn PhysInstrument, note: u8, fs: f64) -> f64 {
    let f0 = midi_to_hz(note);
    let mut notes: Vec<Vec<f64>> = Vec::new();
    for _ in 0..4 {
        inst.note_on(note, 90);
        let sig = render_mono(inst, (0.45 * fs) as usize);
        inst.note_off(note);
        render_mono(inst, (0.35 * fs) as usize);
        let mut harmonics = Vec::new();
        for frame in 0..4 {
            let s = ((0.01 + 0.05 * frame as f64) * fs) as usize;
            harmonics.extend(v3_brass_harmonics_db(&sig[s..s + 4096], fs, f0, 8));
        }
        notes.push(harmonics);
    }
    let (mut sum, mut pairs) = (0.0, 0);
    for a in 0..4 {
        for b in a + 1..4 {
            let d2 = notes[a].iter().zip(&notes[b]).map(|(x, y)| (x - y).powi(2)).sum::<f64>();
            sum += (d2 / notes[a].len() as f64).sqrt();
            pairs += 1;
        }
    }
    sum / pairs as f64
}

#[test]
fn v3_brass_repeated_attacks_differ() {
    let fs = 48_000.0;
    for (kind, note) in V3_BRASS_CASES {
        let mut inst = BrassInstrument::new(kind, fs as f32);
        // v2 repeated the same tongued note to within 0.35-0.9 dB.
        let gap = v3_brass_attack_gap_db(&mut inst, note, fs);
        assert!(gap > 0.8, "{kind:?} {note}: tongued repeats differ by only {gap:.2} dB");
    }
}

/// Upper partials (6..=15) over the lowest three, in dB, and the odd (3..) over even
/// harmonic energy in dB, of a note held at `vel`, plus its crest factor.
fn v3_brass_shape(kind: BrassKind, note: u8, vel: u8, fs: f64) -> (f64, f64, f64) {
    let mut inst = BrassInstrument::new(kind, fs as f32);
    let sig = held_note(&mut inst, note, vel, 1.2, fs);
    let w = &sig[(0.5 * fs) as usize..(0.5 * fs) as usize + 8192];
    let h: Vec<f64> = v3_brass_harmonics_db(w, fs, midi_to_hz(note), 15).iter().map(|d| 10f64.powf(d / 10.0)).collect();
    let low: f64 = h[..3].iter().sum();
    let upper: f64 = h[5..].iter().sum();
    let odd: f64 = (2..13).step_by(2).map(|i| h[i]).sum();
    let even: f64 = (1..13).step_by(2).map(|i| h[i]).sum();
    let rms = (w.iter().map(|x| x * x).sum::<f64>() / w.len() as f64).sqrt();
    let peak = w.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
    (10.0 * (upper / low).log10(), 10.0 * (odd / even).log10(), peak / rms)
}

#[test]
fn v3_brass_ff_steepens_without_square_buzz() {
    let fs = 48_000.0;
    // Upper-partial growth pp -> ff in v2: trumpet 4.1 dB, horn 6.3, trombone 4.6, tuba 0.1.
    for (kind, note) in V3_BRASS_CASES {
        let (pp_tilt, _, _) = v3_brass_shape(kind, note, 30, fs);
        let (ff_tilt, odd_even, crest) = v3_brass_shape(kind, note, 127, fs);
        assert!(ff_tilt - pp_tilt > 7.0, "{kind:?}: upper partials grow only {:.1} dB pp -> ff", ff_tilt - pp_tilt);
        assert!(odd_even < 6.0, "{kind:?}: ff odd/even harmonic energy {odd_even:.1} dB is square-wave like");
        assert!(crest > 2.0, "{kind:?}: ff crest factor {crest:.2} is a flattened buzz");
    }
}

/// Share of the first 40 ms that a one-period-back prediction cannot explain: 0 for a
/// periodic tone, 1 for noise.
fn v3_brass_unpredictable_share(sig: &[f64], fs: f64, f0: f64, from: f64) -> f64 {
    let start = (from * fs) as usize;
    let span = (0.04 * fs) as usize;
    let total: f64 = sig[start..start + span].iter().map(|x| x * x).sum::<f64>().max(1e-30);
    let period = fs / f0;
    let mut best = f64::MAX;
    for step in -20..=20 {
        let p = period * (1.0 + 0.004 * step as f64);
        let mut err = 0.0;
        for i in start + p.ceil() as usize + 1..start + span {
            let pos = i as f64 - p;
            let j = pos.floor() as usize;
            let frac = pos - j as f64;
            let prev = sig[j] * (1.0 - frac) + sig[j + 1] * frac;
            err += (sig[i] - prev).powi(2);
        }
        best = best.min(err);
    }
    best / (2.0 * total)
}

#[test]
fn v3_tuba_and_trombone_onsets_have_air() {
    let fs = 48_000.0;
    // v2 first 40 ms: tuba 0.21, trombone 0.14 unpredictable; the steady tone 0.00.
    for (kind, note, floor) in [(BrassKind::Tuba, 41u8, 0.3), (BrassKind::Trombone, 48, 0.2)] {
        let f0 = midi_to_hz(note);
        let mut inst = BrassInstrument::new(kind, fs as f32);
        let sig = held_note(&mut inst, note, 90, 0.6, fs);
        let onset = v3_brass_unpredictable_share(&sig, fs, f0, 0.0);
        let steady = v3_brass_unpredictable_share(&sig, fs, f0, 0.4);
        assert!(onset > floor, "{kind:?}: onset share {onset:.2}");
        assert!(steady < 0.05, "{kind:?}: the air must give way to a clean tone, steady share {steady:.3}");
    }
}

#[test]
fn v3_brass_variations_are_distinct_instruments_in_tune_and_level() {
    let fs = 48_000.0;
    for (kind, note) in V3_BRASS_CASES {
        let f0 = midi_to_hz(note);
        let render = |variation: u64| {
            let mut inst = BrassInstrument::with_variation(kind, fs as f32, variation);
            held_note(&mut inst, note, 90, 2.4, fs)
        };
        let reference = render(0);
        let again = BrassInstrument::new(kind, fs as f32);
        assert_eq!(reference, held_note(&mut again.clone(), note, 90, 2.4, fs), "variation 0 is the reference instrument");
        let level = |x: &[f64]| (x[(0.3 * fs) as usize..].iter().map(|v| v * v).sum::<f64>() / x.len() as f64).sqrt();
        // Mean pitch over the held note, so a slow drift in one seed does not read as detuning.
        let pitch = |x: &[f64]| {
            let windows: Vec<f64> = (0..6)
                .map(|w| {
                    let s = ((0.4 + 0.3 * w as f64) * fs) as usize;
                    cents_diff(measure_pitch_near(&x[s..s + 16_384], fs, f0).0, f0)
                })
                .collect();
            windows.iter().sum::<f64>() / windows.len() as f64
        };
        for variation in 1..4 {
            let sig = render(variation);
            let drift = pitch(&sig) - pitch(&reference);
            assert!(drift.abs() < 2.0, "{kind:?} variation {variation}: {drift:+.2} cents from the reference");
            let db = 20.0 * (level(&sig) / level(&reference)).log10();
            assert!(db.abs() < 2.0, "{kind:?} variation {variation} is {db:+.1} dB from the reference");
            let diff = sig.iter().zip(&reference).map(|(a, b)| (a - b).abs()).fold(0.0, f64::max);
            assert!(diff > 1e-3, "{kind:?} variation {variation} is a clone of the reference");
        }
    }
}


#[test]
fn v3b_tuba_pedal_register_stays_pitched_without_rattle() {
    let fs = 48_000.0;
    // v3 low notes rattled: crest factor up to 4.8, sub-harmonic share up to -37 dB and upper
    // partials (6..15) above the lowest three, burying the pitched body.
    for vel in [96u8, 110] {
        for note in [26u8, 29, 31, 34] {
            let f0 = midi_to_hz(note);
            let mut inst = BrassInstrument::new(BrassKind::Tuba, fs as f32);
            let sig = held_note(&mut inst, note, vel, 1.3, fs);
            let w = &sig[(0.5 * fs) as usize..(1.2 * fs) as usize];
            let rms = (w.iter().map(|x| x * x).sum::<f64>() / w.len() as f64).sqrt();
            let crest = w.iter().fold(0.0_f64, |m, x| m.max(x.abs())) / rms;
            let h: Vec<f64> = v3_brass_harmonics_db(&w[..8192], fs, f0, 15).iter().map(|d| 10f64.powf(d / 10.0)).collect();
            let tilt = 10.0 * (h[5..].iter().sum::<f64>() / h[..3].iter().sum::<f64>()).log10();
            let mag = magnitude_spectrum(&w[..32_768], 32_768);
            let bin_hz = fs / 32_768.0;
            let band = |hz: f64| mag[(0.985 * hz / bin_hz) as usize..=(1.015 * hz / bin_hz) as usize + 1].iter().map(|m| m * m).sum::<f64>();
            let harmonic: f64 = (1..=16).map(|k| band(k as f64 * f0)).sum();
            let sub: f64 = (0..16).map(|k| band((k as f64 + 0.5) * f0)).sum();
            let sub_db = 10.0 * (sub / harmonic).log10();
            assert!(crest < 4.0, "tuba {note} v{vel}: crest factor {crest:.2} rattles");
            assert!(tilt < -2.0, "tuba {note} v{vel}: upper partials {tilt:+.1} dB over the lowest three");
            assert!(sub_db < -44.0, "tuba {note} v{vel}: sub-harmonic share {sub_db:.1} dB");
        }
    }
}
