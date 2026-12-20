//! Slice 1 integration tests (part 2): all 19 W3C DSP nodes (oscillator/periodic wave,
//! buffer source, biquad 8 types, IIR, stereo & 3D panner, compressor, waveshaper,
//! partitioned convolver, splitter/merger, analyser FFT, media element CORS taint).

use makepad_web_audio::{
    apply_blackman_window, AnalyserState, AudioBufferData, AudioError, AudioGraph, AudioLimits,
    AudioSampleRing, BiquadFilterState, BiquadFilterType, ConvolverIr, DistanceModel, EdgeTarget,
    FftPlan, GraphEdge, GraphEvent, IirFilterState, NodeId, NodeKind, NodeSpec,
    OfflineRenderEngine, OscillatorType, OverSampleType, PannerConfig, PanningModel,
    PeriodicWaveData,
};
use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn assert_near(actual: f32, expected: f32, tol: f32, label: &str) {
    assert!(
        (actual - expected).abs() <= tol,
        "{label}: actual={actual}, expected={expected}, diff={} (tol={tol})",
        (actual - expected).abs()
    );
}

fn connect(g: &mut AudioGraph, src_node: NodeId, src_output: u8, dst: NodeId, input: u8) {
    g.connect(GraphEdge {
        src_node,
        src_output,
        target: EdgeTarget::NodeInput { node: dst, input },
    })
    .unwrap();
}

fn fft_magnitudes(samples: &[f32]) -> Vec<f32> {
    let n = samples.len();
    let plan = FftPlan::new(n).unwrap();
    let mut re = samples.to_vec();
    let mut im = vec![0.0f32; n];
    apply_blackman_window(&mut re);
    plan.forward(&mut re, &mut im);
    (0..n / 2)
        .map(|k| (re[k] * re[k] + im[k] * im[k]).sqrt() / (n as f32))
        .collect()
}

fn peak_bin_around(mags: &[f32], center: usize, radius: usize) -> f32 {
    let lo = center.saturating_sub(radius);
    let hi = (center + radius).min(mags.len() - 1);
    mags[lo..=hi].iter().copied().fold(0.0f32, f32::max)
}

#[test]
fn oscillator_and_periodic_wave_fft_harmonics() {
    let sr = 48_000.0f32;
    let n = 4096usize;
    let limits = AudioLimits::default();

    let render_osc = |osc_type: OscillatorType, freq: f32, custom: Option<Arc<PeriodicWaveData>>| {
        let mut off = OfflineRenderEngine::new(1, n, sr, limits).unwrap();
        let osc = off.graph_mut().add_node(NodeSpec::Oscillator).unwrap();
        if let NodeKind::Oscillator(o) = &mut off.graph_mut().node_mut(osc).unwrap().kind {
            if let Some(w) = custom {
                o.set_periodic_wave(w);
            } else {
                o.set_type(osc_type).unwrap();
            }
            o.frequency.set_value(freq);
            o.start(0.0).unwrap();
        }
        connect(off.graph_mut(), osc, 0, NodeId::DESTINATION, 0);
        off.render_to_completion()
            .unwrap()
            .channel_data(0)
            .unwrap()
            .to_vec()
    };

    let bin_for = |f: f32| ((f as f64) * (n as f64) / (sr as f64)).round() as usize;
    let f0 = 440.0f32;
    let (b1, b2, b3) = (bin_for(f0), bin_for(2.0 * f0), bin_for(3.0 * f0));

    // Sine: strong fundamental, negligible 2nd & 3rd harmonics.
    let mags_sin = fft_magnitudes(&render_osc(OscillatorType::Sine, f0, None));
    let p1 = peak_bin_around(&mags_sin, b1, 2);
    assert!(p1 > 0.15, "sine fundamental peak {p1}");
    assert!(peak_bin_around(&mags_sin, b2, 2) < p1 * 1e-3, "sine 2nd harmonic");
    assert!(peak_bin_around(&mags_sin, b3, 2) < p1 * 1e-3, "sine 3rd harmonic");

    // Square: odd-only harmonics (1st & 3rd present, 2nd absent).
    let mags_sq = fft_magnitudes(&render_osc(OscillatorType::Square, f0, None));
    let sq1 = peak_bin_around(&mags_sq, b1, 2);
    assert!(sq1 > 0.15);
    assert!(peak_bin_around(&mags_sq, b2, 2) < sq1 * 1e-3, "square even harmonic must be absent");
    assert!(peak_bin_around(&mags_sq, b3, 2) > sq1 * 0.25, "square 3rd harmonic present");

    // Triangle: odd-only harmonics (3rd harmonic ~1/9 of fundamental).
    let mags_tri = fft_magnitudes(&render_osc(OscillatorType::Triangle, f0, None));
    let tri1 = peak_bin_around(&mags_tri, b1, 2);
    let tri3 = peak_bin_around(&mags_tri, b3, 2);
    assert!(tri1 > 0.15);
    assert!(peak_bin_around(&mags_tri, b2, 2) < tri1 * 1e-3, "triangle even harmonic absent");
    assert!(tri3 > tri1 * 0.08 && tri3 < tri1 * 0.15, "triangle 3rd harmonic ~1/9");

    // Sawtooth: both 2nd and 3rd harmonics present.
    let mags_saw = fft_magnitudes(&render_osc(OscillatorType::Sawtooth, f0, None));
    let saw1 = peak_bin_around(&mags_saw, b1, 2);
    assert!(peak_bin_around(&mags_saw, b2, 2) > saw1 * 0.4);
    assert!(peak_bin_around(&mags_saw, b3, 2) > saw1 * 0.25);

    // Custom PeriodicWave with 1st and 4th harmonics only.
    let custom = Arc::new(
        PeriodicWaveData::from_fourier(
            &[0.0, 0.0, 0.0, 0.0, 0.0],
            &[0.0, 1.0, 0.0, 0.0, 0.5],
            false,
            8192,
        )
        .unwrap(),
    );
    let mags_c = fft_magnitudes(&render_osc(OscillatorType::Custom, f0, Some(custom)));
    let c1 = peak_bin_around(&mags_c, b1, 2);
    assert!(peak_bin_around(&mags_c, bin_for(4.0 * f0), 2) > c1 * 0.4);
    assert!(peak_bin_around(&mags_c, b2, 2) < c1 * 1e-3);

    // Band-limited anti-aliasing at 10 kHz: 30 kHz harmonic would alias to 18 kHz if un-bandlimited.
    let mags_10k = fft_magnitudes(&render_osc(OscillatorType::Square, 10_000.0, None));
    let fund_10k = peak_bin_around(&mags_10k, bin_for(10_000.0), 3);
    let alias_18k = peak_bin_around(&mags_10k, bin_for(18_000.0), 3);
    assert!(fund_10k > 0.15, "10 kHz fundamental present");
    assert!(alias_18k < fund_10k * 1e-3, "zero aliasing at 18 kHz: {alias_18k} vs {fund_10k}");
}

#[test]
fn buffer_source_loop_detune_and_ended_event() {
    let sr = 48_000.0f32;
    let limits = AudioLimits::default();

    // 1. playbackRate = 2.0 + detune = 1200 cents => total 4x speed.
    let ramp: Vec<f32> = (0..1024).map(|i| i as f32 / 1024.0).collect();
    let buf = Arc::new(AudioBufferData::from_planar(sr, vec![ramp]).unwrap());
    let mut off = OfflineRenderEngine::new(1, 512, sr, limits).unwrap();
    let src = off.graph_mut().add_node(NodeSpec::AudioBufferSource).unwrap();
    if let NodeKind::AudioBufferSource(b) = &mut off.graph_mut().node_mut(src).unwrap().kind {
        b.set_buffer(Some(Arc::clone(&buf))).unwrap();
        b.playback_rate.set_value(2.0);
        b.detune.set_value(1200.0);
        b.start(0.0, None, None).unwrap();
    }
    connect(off.graph_mut(), src, 0, NodeId::DESTINATION, 0);
    let rendered = off.render_to_completion().unwrap();
    let out = rendered.channel_data(0).unwrap();
    assert_near(out[0], 0.0, 1e-5, "4x speed sample 0");
    assert_near(out[10], 40.0 / 1024.0, 1e-5, "4x speed sample 10");
    assert_near(out[255], 1020.0 / 1024.0, 1e-5, "4x speed sample 255");
    assert_near(out[256], 0.0, 1e-6, "ended silence");
    assert!(off.drain_events().contains(&GraphEvent::SourceEnded { node: src }));

    // 2. Loop window [loopStart, loopEnd] + offset + duration -> exact wrap & SourceEnded.
    let mut off2 = OfflineRenderEngine::new(1, 512, sr, limits).unwrap();
    let src2 = off2.graph_mut().add_node(NodeSpec::AudioBufferSource).unwrap();
    if let NodeKind::AudioBufferSource(b) = &mut off2.graph_mut().node_mut(src2).unwrap().kind {
        b.set_buffer(Some(buf)).unwrap();
        b.loop_enabled = true;
        b.loop_start = 100.0 / sr as f64;
        b.loop_end = 200.0 / sr as f64;
        b.start(0.0, Some(150.0 / sr as f64), Some(200.0 / sr as f64))
            .unwrap();
    }
    connect(off2.graph_mut(), src2, 0, NodeId::DESTINATION, 0);
    let r2 = off2.render_to_completion().unwrap();
    let ch = r2.channel_data(0).unwrap();
    assert_near(ch[0], 150.0 / 1024.0, 1e-4, "loop offset start");
    assert_near(ch[50], 100.0 / 1024.0, 1e-4, "loop wrap to loopStart");
    assert_near(ch[150], 100.0 / 1024.0, 1e-4, "second loop wrap");
    assert_near(ch[205], 0.0, 1e-6, "stopped after duration");
    assert!(off2.drain_events().contains(&GraphEvent::SourceEnded { node: src2 }));
}

#[test]
fn biquad_all_8_types_and_frequency_response() {
    let sr = 48_000.0f32;
    let nyq = sr * 0.5;
    let limits = AudioLimits::default();

    let probe = |ft: BiquadFilterType, f0: f32, q: f32, gain: f32, freqs: &[f32]| -> Vec<f32> {
        let mut mag = vec![0.0f32; freqs.len()];
        let mut phase = vec![0.0f32; freqs.len()];
        BiquadFilterState::frequency_response_for(
            ft, f0 as f64, 0.0, q as f64, gain as f64, sr as f64, freqs, &mut mag, &mut phase,
        );
        mag
    };

    let lp = probe(BiquadFilterType::Lowpass, 1000.0, 0.0, 0.0, &[0.0, 1000.0, nyq]);
    assert_near(lp[0], 1.0, 1e-5, "LP DC");
    assert_near(lp[1], 1.0, 1e-4, "LP cutoff");
    assert_near(lp[2], 0.0, 1e-5, "LP Nyquist");
    assert_near(probe(BiquadFilterType::Lowpass, 0.0, 0.0, 0.0, &[500.0])[0], 0.0, 1e-6, "LP f0=0");
    assert_near(probe(BiquadFilterType::Lowpass, nyq, 0.0, 0.0, &[500.0])[0], 1.0, 1e-6, "LP f0=nyq");

    let hp = probe(BiquadFilterType::Highpass, 1000.0, 0.0, 0.0, &[0.0, 1000.0, nyq]);
    assert_near(hp[0], 0.0, 1e-5, "HP DC");
    assert_near(hp[1], 1.0, 1e-4, "HP cutoff");
    assert_near(hp[2], 1.0, 1e-5, "HP Nyquist");
    assert_near(probe(BiquadFilterType::Highpass, 0.0, 0.0, 0.0, &[500.0])[0], 1.0, 1e-6, "HP f0=0");
    assert_near(probe(BiquadFilterType::Highpass, nyq, 0.0, 0.0, &[500.0])[0], 0.0, 1e-6, "HP f0=nyq");

    let bp = probe(BiquadFilterType::Bandpass, 2000.0, 2.0, 0.0, &[0.0, 2000.0, nyq]);
    assert_near(bp[0], 0.0, 1e-5, "BP DC");
    assert_near(bp[1], 1.0, 1e-4, "BP center");
    assert_near(bp[2], 0.0, 1e-5, "BP Nyquist");

    let g6 = 10.0f32.powf(6.0 / 20.0);
    let ls = probe(BiquadFilterType::Lowshelf, 1000.0, 1.0, 6.0, &[0.0, nyq]);
    assert_near(ls[0], g6, 1e-4, "LS DC");
    assert_near(ls[1], 1.0, 1e-4, "LS Nyquist");

    let hs = probe(BiquadFilterType::Highshelf, 1000.0, 1.0, 6.0, &[0.0, nyq]);
    assert_near(hs[0], 1.0, 1e-4, "HS DC");
    assert_near(hs[1], g6, 1e-4, "HS Nyquist");

    let pk = probe(BiquadFilterType::Peaking, 2000.0, 2.0, 6.0, &[0.0, 2000.0, nyq]);
    assert_near(pk[0], 1.0, 1e-5, "PK DC");
    assert_near(pk[1], g6, 1e-4, "PK center");
    assert_near(pk[2], 1.0, 1e-5, "PK Nyquist");

    let nt = probe(BiquadFilterType::Notch, 2000.0, 2.0, 0.0, &[0.0, 2000.0, nyq]);
    assert_near(nt[0], 1.0, 1e-5, "NT DC");
    assert_near(nt[1], 0.0, 1e-5, "NT center");
    assert_near(nt[2], 1.0, 1e-5, "NT Nyquist");

    for m in probe(BiquadFilterType::Allpass, 2000.0, 2.0, 0.0, &[0.0, 500.0, 2000.0, nyq]) {
        assert_near(m, 1.0, 1e-5, "AP magnitude");
    }

    // Compare getFrequencyResponse vs measured offline steady-state sine gain (< 0.1 dB) for all 8 types.
    let all_types = [
        BiquadFilterType::Lowpass,
        BiquadFilterType::Highpass,
        BiquadFilterType::Bandpass,
        BiquadFilterType::Lowshelf,
        BiquadFilterType::Highshelf,
        BiquadFilterType::Peaking,
        BiquadFilterType::Notch,
        BiquadFilterType::Allpass,
    ];
    let test_freq = 1500.0f32;
    for ft in all_types {
        let mut off = OfflineRenderEngine::new(1, 4096, sr, limits).unwrap();
        let osc = off.graph_mut().add_node(NodeSpec::Oscillator).unwrap();
        let bq = off.graph_mut().add_node(NodeSpec::BiquadFilter).unwrap();
        if let NodeKind::Oscillator(o) = &mut off.graph_mut().node_mut(osc).unwrap().kind {
            o.frequency.set_value(test_freq);
            o.start(0.0).unwrap();
        }
        let (mut expected_mag, mut expected_ph) = ([0.0f32; 1], [0.0f32; 1]);
        if let NodeKind::BiquadFilter(f) = &mut off.graph_mut().node_mut(bq).unwrap().kind {
            f.filter_type = ft;
            f.frequency.set_value(1000.0);
            f.q.set_value(1.5);
            f.gain.set_value(6.0);
            f.get_frequency_response(&[test_freq], &mut expected_mag, &mut expected_ph)
                .unwrap();
        }
        connect(off.graph_mut(), osc, 0, bq, 0);
        connect(off.graph_mut(), bq, 0, NodeId::DESTINATION, 0);
        let rendered = off.render_to_completion().unwrap();
        let tail = &rendered.channel_data(0).unwrap()[2048..4096];
        let rms = (tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).sqrt();
        let measured = rms * std::f32::consts::SQRT_2;
        let db_err = (20.0 * (measured / expected_mag[0]).log10()).abs();
        assert!(db_err < 0.1, "biquad {ft:?}: measured={measured}, expected={}, err={db_err} dB", expected_mag[0]);
    }
}

#[test]
fn iir_filter_stability_and_frequency_response() {
    let sr = 48_000.0f32;
    let limits = AudioLimits::default();

    assert!(matches!(IirFilterState::new(&[], &[1.0], sr), Err(AudioError::NotSupported(_))));
    assert!(matches!(IirFilterState::new(&vec![1.0; 21], &[1.0], sr), Err(AudioError::NotSupported(_))));
    assert!(matches!(IirFilterState::new(&[1.0], &[0.0, 0.5], sr), Err(AudioError::InvalidState(_))));
    assert!(matches!(IirFilterState::new(&[0.0, 0.0], &[1.0, 0.5], sr), Err(AudioError::InvalidState(_))));

    let w0 = 2.0 * PI * 1000.0 / sr as f64;
    let c = w0.cos();
    let alpha = w0.sin() / std::f64::consts::SQRT_2;
    let ff = vec![(1.0 - c) * 0.5, 1.0 - c, (1.0 - c) * 0.5];
    let fb = vec![1.0 + alpha, -2.0 * c, 1.0 - alpha];

    let iir = IirFilterState::new(&ff, &fb, sr).unwrap();
    let freqs = [100.0f32, 500.0, 1000.0, 2000.0, 8000.0];
    let (mut iir_mag, mut iir_ph, mut bq_mag, mut bq_ph) = ([0.0; 5], [0.0; 5], [0.0; 5], [0.0; 5]);
    iir.get_frequency_response(&freqs, &mut iir_mag, &mut iir_ph).unwrap();
    let q_butter_db = 20.0 * (std::f64::consts::FRAC_1_SQRT_2).log10();
    BiquadFilterState::frequency_response_for(
        BiquadFilterType::Lowpass, 1000.0, 0.0, q_butter_db, 0.0, sr as f64, &freqs, &mut bq_mag, &mut bq_ph,
    );
    for i in 0..freqs.len() {
        assert_near(iir_mag[i], bq_mag[i], 1e-4, "IIR vs Biquad mag");
        assert_near(iir_ph[i], bq_ph[i], 1e-4, "IIR vs Biquad phase");
    }

    let render_with = |use_iir: bool| {
        let mut off = OfflineRenderEngine::new(1, 512, sr, limits).unwrap();
        let osc = off.graph_mut().add_node(NodeSpec::Oscillator).unwrap();
        if let NodeKind::Oscillator(o) = &mut off.graph_mut().node_mut(osc).unwrap().kind {
            o.frequency.set_value(1000.0);
            o.start(0.0).unwrap();
        }
        let filt = if use_iir {
            off.graph_mut()
                .add_node(NodeSpec::IirFilter { feedforward: ff.clone(), feedback: fb.clone() })
                .unwrap()
        } else {
            let b = off.graph_mut().add_node(NodeSpec::BiquadFilter).unwrap();
            if let NodeKind::BiquadFilter(f) = &mut off.graph_mut().node_mut(b).unwrap().kind {
                f.frequency.set_value(1000.0);
                f.q.set_value(q_butter_db as f32);
            }
            b
        };
        connect(off.graph_mut(), osc, 0, filt, 0);
        connect(off.graph_mut(), filt, 0, NodeId::DESTINATION, 0);
        off.render_to_completion().unwrap().channel_data(0).unwrap().to_vec()
    };
    let (y_iir, y_bq) = (render_with(true), render_with(false));
    for i in 0..512 {
        assert_near(y_iir[i], y_bq[i], 1e-4, "IIR vs Biquad waveform");
    }

    // Feedback is normalised by a[0]: a = [2, 1.8] is a = [1, 0.9] at half the gain, exact down to
    // the smallest normal float (only subnormals flush between nodes; 0.9^n gets there by n = 830).
    let impulse_response = |feedback: Vec<f64>| {
        let mut off = OfflineRenderEngine::new(1, 1024, sr, limits).unwrap();
        let src = off.graph_mut().add_node(NodeSpec::ConstantSource).unwrap();
        if let NodeKind::ConstantSource(c) = &mut off.graph_mut().node_mut(src).unwrap().kind {
            c.start(0.0).unwrap();
            c.stop(1.0 / sr as f64).unwrap();
        }
        let filt = off.graph_mut().add_node(NodeSpec::IirFilter { feedforward: vec![1.0], feedback }).unwrap();
        connect(off.graph_mut(), src, 0, filt, 0);
        connect(off.graph_mut(), filt, 0, NodeId::DESTINATION, 0);
        off.render_to_completion().unwrap().channel_data(0).unwrap().to_vec()
    };
    let (unit, scaled) = (impulse_response(vec![1.0, 0.9]), impulse_response(vec![2.0, 1.8]));
    assert_eq!(unit[0], 1.0, "impulse through the unit-gain IIR");
    let normal_tail = (0..1024).filter(|&i| unit[i].abs() >= f32::MIN_POSITIVE * 2.0).count();
    assert!(normal_tail > 820, "the impulse response reaches the smallest normal floats ({normal_tail} samples)");
    for i in 0..1024 {
        let expected = if (unit[i] * 0.5).abs() < f32::MIN_POSITIVE { 0.0 } else { unit[i] * 0.5 };
        assert_eq!(scaled[i], expected, "normalised IIR sample {i}");
    }
}

#[test]
fn varying_stereo_pan_matches_fixed_gains_and_all_listener_timelines_advance() {
    use makepad_web_audio::{AudioBus, AudioListenerState, StereoPannerState};

    let mut input = AudioBus::new(2, 2);
    input.channel_mut(0).fill(0.25);
    input.channel_mut(1).fill(-0.75);
    let mut output = AudioBus::new(2, 2);
    let pan = [-1.0, -0.5, 0.0, 0.5, 1.0];
    output.set_frames(pan.len());
    StereoPannerState::new(8).process(0, 48_000.0, &input, Some(&pan), &mut output, &mut drop);
    for (i, &value) in pan.iter().enumerate() {
        let mut fixed = StereoPannerState::new(8);
        fixed.pan.set_value(value);
        let mut reference = AudioBus::new(2, 2);
        fixed.process(0, 48_000.0, &input, None, &mut reference, &mut drop);
        assert_eq!(output.channel(0)[i], reference.channel(0)[0]);
        assert_eq!(output.channel(1)[i], reference.channel(1)[0]);
    }

    let mut listener = AudioListenerState::new(8);
    listener.position_x.set_value_at_time(1.0, 32.0 / 48_000.0).unwrap();
    listener.param_mut(8).unwrap().set_value(0.75);
    listener.evaluate_quantum(0, 48_000.0, 128, &mut drop);
    assert!(!listener.q_constant);
    assert_eq!(listener.q_up_z, [0.75; 128]);
}

#[test]
fn fixed_spatial_pan_matches_per_frame_modulation_through_hrtf() {
    use makepad_web_audio::{AudioBus, AudioListenerState, PannerNodeState, PanningModel};

    let mut listener = AudioListenerState::new(8);
    listener.evaluate_quantum(0, 48_000.0, 128, &mut drop);
    for channels in [1, 2] {
        let mut input = AudioBus::new(2, channels);
        input.channel_mut(0)[0] = 0.75;
        input.channel_mut(1)[1] = -0.5;
        let mut fixed = PannerNodeState::new(8);
        fixed.config.panning_model = PanningModel::Hrtf;
        fixed.position_x.set_value(-0.75);
        fixed.position_z.set_value(-1.0);
        let mut varying = fixed.clone();
        let mut a = AudioBus::new(2, 2);
        let mut b = a.clone();
        let mut mods = [None; 6];
        mods[5] = Some(&[0.0; 128][..]);
        fixed.process(0, 48_000.0, &listener, &input, [None; 6], &mut a, &mut drop);
        varying.process(0, 48_000.0, &listener, &input, mods, &mut b, &mut drop);
        assert_eq!(a.channel(0), b.channel(0));
        assert_eq!(a.channel(1), b.channel(1));
    }
}

#[test]
fn stereo_panner_and_3d_panner_equalpower_distance_cone() {
    let sr = 48_000.0f32;
    let limits = AudioLimits::default();

    let render_stereo_pan = |pan: f32| -> (f32, f32) {
        let mut off = OfflineRenderEngine::new(2, 128, sr, limits).unwrap();
        let src = off.graph_mut().add_node(NodeSpec::ConstantSource).unwrap();
        let sp = off.graph_mut().add_node(NodeSpec::StereoPanner).unwrap();
        if let NodeKind::ConstantSource(c) = &mut off.graph_mut().node_mut(src).unwrap().kind {
            c.start(0.0).unwrap();
        }
        if let NodeKind::StereoPanner(p) = &mut off.graph_mut().node_mut(sp).unwrap().kind {
            p.pan.set_value(pan);
        }
        connect(off.graph_mut(), src, 0, sp, 0);
        connect(off.graph_mut(), sp, 0, NodeId::DESTINATION, 0);
        let buf = off.render_to_completion().unwrap();
        (buf.channel_data(0).unwrap()[0], buf.channel_data(1).unwrap()[0])
    };
    let (l, r) = render_stereo_pan(-1.0);
    assert_near(l, 1.0, 1e-5, "pan=-1 L");
    assert_near(r, 0.0, 1e-5, "pan=-1 R");
    let (l, r) = render_stereo_pan(0.0);
    assert_near(l, std::f32::consts::FRAC_1_SQRT_2, 1e-4, "pan=0 L");
    assert_near(r, std::f32::consts::FRAC_1_SQRT_2, 1e-4, "pan=0 R");
    let (l, r) = render_stereo_pan(1.0);
    assert_near(l, 0.0, 1e-5, "pan=+1 L");
    assert_near(r, 1.0, 1e-5, "pan=+1 R");

    let render_panner = |cfg: PannerConfig, pos: [f32; 3], orient: [f32; 3], lst_fwd: [f32; 3]| {
        let mut off = OfflineRenderEngine::new(2, 128, sr, limits).unwrap();
        let src = off.graph_mut().add_node(NodeSpec::ConstantSource).unwrap();
        let pn = off.graph_mut().add_node(NodeSpec::Panner).unwrap();
        if let NodeKind::ConstantSource(c) = &mut off.graph_mut().node_mut(src).unwrap().kind {
            c.start(0.0).unwrap();
        }
        if let NodeKind::Panner(p) = &mut off.graph_mut().node_mut(pn).unwrap().kind {
            p.set_config(cfg).unwrap();
            p.position_x.set_value(pos[0]);
            p.position_y.set_value(pos[1]);
            p.position_z.set_value(pos[2]);
            p.orientation_x.set_value(orient[0]);
            p.orientation_y.set_value(orient[1]);
            p.orientation_z.set_value(orient[2]);
        }
        off.graph_mut().listener.forward_x.set_value(lst_fwd[0]);
        off.graph_mut().listener.forward_y.set_value(lst_fwd[1]);
        off.graph_mut().listener.forward_z.set_value(lst_fwd[2]);
        connect(off.graph_mut(), src, 0, pn, 0);
        connect(off.graph_mut(), pn, 0, NodeId::DESTINATION, 0);
        let buf = off.render_to_completion().unwrap();
        (buf.channel_data(0).unwrap()[64], buf.channel_data(1).unwrap()[64])
    };

    let inv_cfg = PannerConfig {
        distance_model: DistanceModel::Inverse,
        ref_distance: 1.0,
        rolloff_factor: 1.0,
        ..PannerConfig::default()
    };
    let (l, r) = render_panner(inv_cfg, [10.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]);
    assert_near(l, 0.0, 1e-5, "inverse right L");
    assert_near(r, 0.1, 1e-5, "inverse right R");

    let lin_cfg = PannerConfig {
        distance_model: DistanceModel::Linear,
        ref_distance: 2.0,
        max_distance: 12.0,
        rolloff_factor: 0.5,
        ..PannerConfig::default()
    };
    let (l, r) = render_panner(lin_cfg, [7.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]);
    assert_near(l, 0.0, 1e-5, "linear L");
    assert_near(r, 0.75, 1e-5, "linear R");

    let exp_cfg = PannerConfig {
        distance_model: DistanceModel::Exponential,
        ref_distance: 2.0,
        rolloff_factor: 2.0,
        ..PannerConfig::default()
    };
    let (l, r) = render_panner(exp_cfg, [4.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]);
    assert_near(l, 0.0, 1e-5, "exp L");
    assert_near(r, 0.25, 1e-5, "exp R");

    let cone_cfg = PannerConfig {
        cone_inner_angle: 60.0,
        cone_outer_angle: 120.0,
        cone_outer_gain: 0.25,
        ..inv_cfg
    };
    let (l, r) = render_panner(cone_cfg, [1.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]);
    assert_near(l, 0.0, 1e-5, "cone L");
    assert_near(r, 0.25, 1e-5, "cone R");

    let (l, r) = render_panner(inv_cfg, [10.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 0.0, 0.0]);
    assert_near(l, 0.1 * std::f32::consts::FRAC_1_SQRT_2, 1e-5, "rotated listener L");
    assert_near(r, 0.1 * std::f32::consts::FRAC_1_SQRT_2, 1e-5, "rotated listener R");

    let hrtf_cfg = PannerConfig { panning_model: PanningModel::Hrtf, ..inv_cfg };
    let (lh, rh) = render_panner(hrtf_cfg, [10.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]);
    assert!(rh > 0.08 && lh.abs() < 1e-3, "HRTF right pan: L={lh}, R={rh}");
}

#[test]
fn hrtf_panner_response_depends_on_elevation() {
    // Sources straight ahead, above or below the listener (azimuth 0, rolloff 0): only the
    // HRTF's elevation cue (the pinna echoes) can tell them apart.
    let sr = 44_100.0f32;
    let render = |pos: [f32; 3]| -> (Vec<f32>, Vec<f32>) {
        let mut off = OfflineRenderEngine::new(2, 1024, sr, AudioLimits::default()).unwrap();
        let osc = off.graph_mut().add_node(NodeSpec::Oscillator).unwrap();
        let pn = off.graph_mut().add_node(NodeSpec::Panner).unwrap();
        if let NodeKind::Oscillator(o) = &mut off.graph_mut().node_mut(osc).unwrap().kind {
            o.start(0.0).unwrap();
        }
        if let NodeKind::Panner(p) = &mut off.graph_mut().node_mut(pn).unwrap().kind {
            let cfg = PannerConfig {
                panning_model: PanningModel::Hrtf,
                rolloff_factor: 0.0,
                ..PannerConfig::default()
            };
            p.set_config(cfg).unwrap();
            p.position_x.set_value(pos[0]);
            p.position_y.set_value(pos[1]);
            p.position_z.set_value(pos[2]);
        }
        connect(off.graph_mut(), osc, 0, pn, 0);
        connect(off.graph_mut(), pn, 0, NodeId::DESTINATION, 0);
        let buf = off.render_to_completion().unwrap();
        (buf.channel_data(0).unwrap().to_vec(), buf.channel_data(1).unwrap().to_vec())
    };
    let rel_diff = |a: &[f32], b: &[f32]| {
        let peak = a.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(peak > 0.1, "HRTF output must not be silent (peak {peak})");
        a.iter().zip(b).fold(0.0f32, |m, (x, y)| m.max((x - y).abs())) / peak
    };
    let (up_l, up_r) = render([0.0, 1.0, -1.0]);
    let (down_l, _) = render([0.0, -1.0, -1.0]);
    let (over_l, _) = render([0.0, std::f32::consts::SQRT_2, 0.0]);
    assert_eq!(up_l, up_r, "a source at azimuth 0 reaches both ears alike");
    let d = rel_diff(&up_l, &down_l);
    assert!(d >= 0.01, "elevation +45 vs -45 must differ, relative max diff {d}");
    let d = rel_diff(&over_l, &down_l);
    assert!(d >= 0.01, "elevation +90 vs -45 must differ, relative max diff {d}");
}

#[test]
fn dynamics_compressor_reduces_loud_signal_and_reports_reduction() {
    let sr = 48_000.0f32;
    let limits = AudioLimits::default();
    let mut off = OfflineRenderEngine::new(1, 8192, sr, limits).unwrap();
    let osc = off.graph_mut().add_node(NodeSpec::Oscillator).unwrap();
    let comp = off.graph_mut().add_node(NodeSpec::DynamicsCompressor).unwrap();
    if let NodeKind::Oscillator(o) = &mut off.graph_mut().node_mut(osc).unwrap().kind {
        o.frequency.set_value(440.0);
        o.start(0.0).unwrap();
    }
    let red_handle = if let NodeKind::DynamicsCompressor(c) =
        &mut off.graph_mut().node_mut(comp).unwrap().kind
    {
        c.threshold.set_value(-24.0);
        c.ratio.set_value(12.0);
        c.knee.set_value(0.0);
        c.reduction_handle()
    } else {
        unreachable!()
    };
    connect(off.graph_mut(), osc, 0, comp, 0);
    connect(off.graph_mut(), comp, 0, NodeId::DESTINATION, 0);
    let buf = off.render_to_completion().unwrap();
    let tail = &buf.channel_data(0).unwrap()[4096..8192];
    let peak = tail.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
    let peak_dbfs = 20.0 * peak.max(1e-12).log10();
    let reduction_db = f32::from_bits(red_handle.load(Ordering::Acquire));

    // A full-scale input lands on the curve at -24 + 24/12 = -22 dB; the automatic makeup gain
    // gives back 0.6 of that, leaving -8.8 dBFS. The reported reduction excludes the makeup.
    assert!((peak_dbfs + 8.8).abs() < 0.5, "compressed 0 dBFS sine must settle near -8.8 dBFS, got {peak_dbfs:.2}");
    assert!(reduction_db < -10.0, "reduction_db() must be < -10.0 dB, got {reduction_db:.2}");
}

#[test]
fn waveshaper_curve_and_oversampling() {
    let sr = 48_000.0f32;
    let n = 4096usize;
    let limits = AudioLimits::default();
    let curve: Arc<[f32]> = (0..1025)
        .map(|i| {
            let x = -1.0 + 2.0 * (i as f32 / 1024.0);
            x * x * x
        })
        .collect::<Vec<_>>()
        .into();

    let run_shaper = |freq: f32, os: OverSampleType| -> Vec<f32> {
        let mut off = OfflineRenderEngine::new(1, n + 1024, sr, limits).unwrap();
        let osc = off.graph_mut().add_node(NodeSpec::Oscillator).unwrap();
        let ws = off.graph_mut().add_node(NodeSpec::WaveShaper).unwrap();
        if let NodeKind::Oscillator(o) = &mut off.graph_mut().node_mut(osc).unwrap().kind {
            o.frequency.set_value(freq);
            o.start(0.0).unwrap();
        }
        if let NodeKind::WaveShaper(w) = &mut off.graph_mut().node_mut(ws).unwrap().kind {
            w.set_curve(Some(Arc::clone(&curve)), limits.max_waveshaper_curve_len).unwrap();
            w.oversample = os;
        }
        connect(off.graph_mut(), osc, 0, ws, 0);
        connect(off.graph_mut(), ws, 0, NodeId::DESTINATION, 0);
        off.render_to_completion().unwrap().channel_data(0).unwrap()[1024..1024 + n].to_vec()
    };

    let bin_for = |f: f32| ((f as f64) * (n as f64) / (sr as f64)).round() as usize;

    for os in [OverSampleType::None, OverSampleType::TwoX, OverSampleType::FourX] {
        let mags = fft_magnitudes(&run_shaper(1000.0, os));
        let ratio = peak_bin_around(&mags, bin_for(3000.0), 3)
            / peak_bin_around(&mags, bin_for(1000.0), 3);
        assert!((ratio - (1.0 / 3.0)).abs() < 0.05, "x^3 ratio ({os:?}): {ratio:.4}");
    }

    let alias_none = peak_bin_around(&fft_magnitudes(&run_shaper(10_000.0, OverSampleType::None)), bin_for(18_000.0), 3);
    let alias_2x = peak_bin_around(&fft_magnitudes(&run_shaper(10_000.0, OverSampleType::TwoX)), bin_for(18_000.0), 3);
    let alias_4x = peak_bin_around(&fft_magnitudes(&run_shaper(10_000.0, OverSampleType::FourX)), bin_for(18_000.0), 3);
    assert!(alias_none > 0.04, "expected 18 kHz alias on None: {alias_none}");
    assert!(alias_2x < alias_none * 0.25, "2x alias reduction: {alias_2x} vs {alias_none}");
    assert!(alias_4x < alias_none * 0.25, "4x alias reduction: {alias_4x} vs {alias_none}");
}

#[test]
fn convolver_impulse_identity_and_delay_tail() {
    let sr = 48_000.0f32;
    let limits = AudioLimits::default();
    let sig_len = 4096usize;
    let input_sig: Vec<f32> = (0..sig_len)
        .map(|i| {
            let t = i as f64 / sr as f64;
            (0.6 * (2.0 * PI * 330.0 * t).sin() + 0.3 * (2.0 * PI * 1470.0 * t).cos()) as f32
        })
        .collect();

    let run_conv = |ir_samples: Vec<f32>, out_len: usize| -> Vec<f32> {
        let ir_buf = AudioBufferData::from_planar(sr, vec![ir_samples]).unwrap();
        let ir = ConvolverIr::from_buffer(&ir_buf, false, limits.max_convolver_frames).unwrap();
        let src_buf = Arc::new(AudioBufferData::from_planar(sr, vec![input_sig.clone()]).unwrap());
        let mut off = OfflineRenderEngine::new(1, out_len, sr, limits).unwrap();
        let src = off.graph_mut().add_node(NodeSpec::AudioBufferSource).unwrap();
        let conv = off.graph_mut().add_node(NodeSpec::Convolver).unwrap();
        if let NodeKind::AudioBufferSource(b) = &mut off.graph_mut().node_mut(src).unwrap().kind {
            b.set_buffer(Some(src_buf)).unwrap();
            b.start(0.0, None, None).unwrap();
        }
        if let NodeKind::Convolver(c) = &mut off.graph_mut().node_mut(conv).unwrap().kind {
            c.set_ir(Some(Box::new(ir)));
        }
        connect(off.graph_mut(), src, 0, conv, 0);
        connect(off.graph_mut(), conv, 0, NodeId::DESTINATION, 0);
        off.render_to_completion().unwrap().channel_data(0).unwrap().to_vec()
    };

    // 1. Unit impulse at sample 0 -> zero latency identity (< 1e-5).
    let out_id = run_conv(vec![1.0], sig_len);
    for i in 0..sig_len {
        assert_near(out_id[i], input_sig[i], 1e-5, "convolver identity");
    }

    // 2. Delayed impulses at sample 2000 (tail q=0) and 2500 (amortized tail q=1).
    for delay in [2000usize, 2500usize] {
        let mut ir_delay = vec![0.0f32; delay + 1];
        ir_delay[delay] = 1.0;
        let out_d = run_conv(ir_delay, sig_len + delay);
        for i in 0..delay {
            assert_near(out_d[i], 0.0, 1e-5, "convolver pre-delay silence");
        }
        for i in 0..sig_len {
            assert_near(out_d[delay + i], input_sig[i], 1e-5, "convolver tail shift");
        }
    }
}

#[test]
fn splitter_merger_roundtrip_and_analyser_fft() {
    let sr = 48_000.0f32;
    let limits = AudioLimits::default();

    // 1. Split stereo (0.25, -0.75) -> swap L/R via ChannelMergerNode -> (-0.75, 0.25).
    {
        let mut off = OfflineRenderEngine::new(2, 256, sr, limits).unwrap();
        let stereo_buf = Arc::new(
            AudioBufferData::from_planar(sr, vec![vec![0.25; 256], vec![-0.75; 256]]).unwrap(),
        );
        let src = off.graph_mut().add_node(NodeSpec::AudioBufferSource).unwrap();
        let split = off.graph_mut().add_node(NodeSpec::ChannelSplitter { num_outputs: 2 }).unwrap();
        let merge = off.graph_mut().add_node(NodeSpec::ChannelMerger { num_inputs: 2 }).unwrap();
        if let NodeKind::AudioBufferSource(b) = &mut off.graph_mut().node_mut(src).unwrap().kind {
            b.set_buffer(Some(stereo_buf)).unwrap();
            b.start(0.0, None, None).unwrap();
        }
        connect(off.graph_mut(), src, 0, split, 0);
        connect(off.graph_mut(), split, 0, merge, 1);
        connect(off.graph_mut(), split, 1, merge, 0);
        connect(off.graph_mut(), merge, 0, NodeId::DESTINATION, 0);
        let buf = off.render_to_completion().unwrap();
        assert_near(buf.channel_data(0).unwrap()[10], -0.75, 1e-6, "swapped L");
        assert_near(buf.channel_data(1).unwrap()[10], 0.25, 1e-6, "swapped R");
    }

    // 2. Feed 1 kHz sine into AnalyserNode (fftSize = 2048) -> peak bin == 43.
    {
        let tap = Arc::new(AudioSampleRing::new(1, 32_768, sr as u32));
        let mut analyser_js = AnalyserState::new(Arc::clone(&tap));
        analyser_js.set_fft_size(2048).unwrap();
        analyser_js.set_smoothing_time_constant(0.0).unwrap();

        let mut off = OfflineRenderEngine::new(1, 4096, sr, limits).unwrap();
        let osc = off.graph_mut().add_node(NodeSpec::Oscillator).unwrap();
        let an = off.graph_mut().add_node(NodeSpec::Analyser { tap_ring: tap }).unwrap();
        if let NodeKind::Oscillator(o) = &mut off.graph_mut().node_mut(osc).unwrap().kind {
            o.frequency.set_value(1000.0);
            o.start(0.0).unwrap();
        }
        connect(off.graph_mut(), osc, 0, an, 0);
        connect(off.graph_mut(), an, 0, NodeId::DESTINATION, 0);
        let rendered = off.render_to_completion().unwrap();

        let mut freq_db = vec![0.0f32; analyser_js.frequency_bin_count()];
        analyser_js.get_float_frequency_data(&mut freq_db);
        let peak_bin = freq_db
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
            .unwrap()
            .0;
        assert_eq!(peak_bin, 43, "1 kHz sine peak bin at 48 kHz / 2048 FFT must be 43");

        let mut freq_u8 = vec![0u8; analyser_js.frequency_bin_count()];
        analyser_js.get_byte_frequency_data(&mut freq_u8);
        assert!(freq_u8[43] > 200, "byte FFT bin 43 strong: {}", freq_u8[43]);

        let mut td = vec![0.0f32; 2048];
        analyser_js.get_float_time_domain_data(&mut td);
        let expected_tail = &rendered.channel_data(0).unwrap()[2048..4096];
        for i in 0..2048 {
            assert_near(td[i], expected_tail[i], 1e-6, "analyser time domain waveform");
        }
    }
}

#[test]
fn media_element_source_cors_taint_silences_output() {
    let sr = 48_000.0f32;
    let limits = AudioLimits::default();
    let ring = Arc::new(AudioSampleRing::new(2, 4096, sr as u32));
    let taint = Arc::new(AtomicBool::new(false));

    let mut pcm = vec![0.0f32; 512 * 2];
    for i in 0..512 {
        let s = (2.0 * PI * 440.0 * i as f64 / sr as f64).sin() as f32;
        pcm[2 * i] = s;
        pcm[2 * i + 1] = -s;
    }
    assert_eq!(ring.push_interleaved_stereo(&pcm), 512);

    let mut graph = AudioGraph::new(sr, 2, limits, None, None);
    let src = graph
        .add_node(NodeSpec::MediaElementSource {
            ring: Arc::clone(&ring),
            taint_flag: Arc::clone(&taint),
        })
        .unwrap();
    connect(&mut graph, src, 0, NodeId::DESTINATION, 0);

    let (mut out_l, mut out_r) = ([0.0f32; 128], [0.0f32; 128]);
    graph.render_quantum_stereo(&mut out_l, &mut out_r);
    assert_eq!(ring.buffered_frames(), 384);
    assert!(out_l.iter().any(|&x| x.abs() > 0.5), "untainted media element outputs audio");
    assert_near(out_l[10], pcm[20], 1e-6, "untainted L sample");
    assert_near(out_r[10], pcm[21], 1e-6, "untainted R sample");

    // Flip taint_flag = true: ring keeps draining (A/V sync intact) while output is strictly 0.0.
    taint.store(true, Ordering::Release);
    graph.render_quantum_stereo(&mut out_l, &mut out_r);
    assert_eq!(ring.buffered_frames(), 256, "tainted node must continue draining ring");
    for i in 0..128 {
        assert_eq!(out_l[i], 0.0, "tainted L must be strictly 0.0");
        assert_eq!(out_r[i], 0.0, "tainted R must be strictly 0.0");
    }

    // MediaStreamDestination -> MediaStreamSource roundtrip & enabled=false silence.
    let stream_ring = Arc::new(AudioSampleRing::new(2, 4096, sr as u32));
    let enabled = Arc::new(AtomicBool::new(true));
    let mut g2 = AudioGraph::new(sr, 2, limits, None, None);
    let cs = g2.add_node(NodeSpec::ConstantSource).unwrap();
    if let NodeKind::ConstantSource(c) = &mut g2.node_mut(cs).unwrap().kind {
        c.offset.set_value(0.5);
        c.start(0.0).unwrap();
    }
    let msd = g2
        .add_node(NodeSpec::MediaStreamDestination { ring: Arc::clone(&stream_ring) })
        .unwrap();
    let mss = g2
        .add_node(NodeSpec::MediaStreamSource {
            ring: Arc::clone(&stream_ring),
            enabled: Arc::clone(&enabled),
            muted: Arc::new(AtomicBool::new(false)),
            ended: Arc::new(AtomicBool::new(false)),
        })
        .unwrap();
    connect(&mut g2, cs, 0, msd, 0);
    connect(&mut g2, mss, 0, NodeId::DESTINATION, 0);
    g2.render_quantum_stereo(&mut out_l, &mut out_r);
    g2.render_quantum_stereo(&mut out_l, &mut out_r);
    assert_near(out_l[0], 0.5, 1e-6, "MediaStream roundtrip");
    enabled.store(false, Ordering::Release);
    g2.render_quantum_stereo(&mut out_l, &mut out_r);
    assert_eq!(out_l[0], 0.0, "disabled MediaStream track outputs silence");
}

#[test]
fn stereo_tails_and_multichannel_delay_preserved_when_input_narrows() {
    use makepad_web_audio::{AudioBus, DelayNodeState};
    let sr = 48_000.0f32;

    // Right-only stereo impulse at end of quantum 0 into BiquadFilter, followed by mono silence:
    // right channel tail must drain across quantum 1.
    let mut biquad = BiquadFilterState::new(sr, 64);
    biquad.filter_type = BiquadFilterType::Lowpass;
    biquad.frequency.set_value(1000.0);
    let mut in_stereo = AudioBus::new_max(2);
    in_stereo.channel_mut(1)[127] = 1.0;
    let mut out = AudioBus::new_max(2);
    biquad.process(0, sr, &in_stereo, None, None, None, None, &mut out, &mut drop);
    assert_eq!(out.channels(), 2);
    let in_mono = AudioBus::new_max(1);
    biquad.process(128, sr, &in_mono, None, None, None, None, &mut out, &mut drop);
    assert_eq!(out.channels(), 2, "BiquadFilter must keep stereo tail width when input narrows");
    assert!(out.channel(1).iter().any(|&v| v.abs() > 1e-4), "right channel tail must continue");

    // 6-channel DelayNode at 10s / 48kHz preserves all 6 channels.
    let mut delay = DelayNodeState::new(10.0, 10.0, sr, 64).unwrap();
    let mut in_6ch = AudioBus::new(6, 6);
    in_6ch.channel_mut(5).fill(0.75);
    let mut out_6ch = AudioBus::new(6, 6);
    delay.process(0, sr, &in_6ch, None, &mut out_6ch, &mut drop);
    assert_eq!(out_6ch.channels(), 6);
    assert_near(out_6ch.channel(5)[0], 0.75, 1e-6, "6th delay channel preserved");
}
