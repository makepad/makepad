#![forbid(unsafe_code)]

//! MRT3 real-weight verification, GPU-vs-CPU parity audit, WAV rendering, and
//! native release per-frame latency benchmark.
//!
//! Usage:
//!   mrt3_bench --weights DIR [--precision q8_0|bf16|f32]
//!     [--stage all|load|codec|parity|bench|wav]
//!     [--parity-frames 5] [--warmup 10] [--bench-frames 60]
//!     [--wav-seconds 8] [--out-wav PATH] [--seed 42]

use makepad_ai_music::mrt3::depthformer::{depthformer_step_traced, DepthformerState};
use makepad_ai_music::mrt3::gpu_accel::Mrt3GpuEngine;
use makepad_ai_music::mrt3::pipeline::Mrt3Pipeline;
use makepad_ai_music::mrt3::spectrostream::{SpectroStreamDecoder, SpectroStreamEncoder};
use makepad_ai_music::mrt3::weights::Mrt3Weights;
use makepad_ai_music::mrt3::{
    Mrt3Control, Mrt3ExecMode, Mrt3MirrorConfig, Mrt3Role, Mrt3WeightPrecision, StyleInput,
    MRT3_FRAME_RATE_HZ, MRT3_FRAME_SAMPLES, MRT3_INPUT_CODEC_CHANNELS, MRT3_MULAN_CHANNELS,
    MRT3_OUTPUT_CODEC_CHANNELS, MRT3_OUTPUT_GAIN, MRT3_SAMPLE_RATE, SILENT_SPECTROSTREAM_TOKENS,
};
use std::path::{Path, PathBuf};
use std::time::Instant;

const FRAME_FLOATS: usize = MRT3_FRAME_SAMPLES * 2;

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn parse_precision(s: &str) -> Mrt3WeightPrecision {
    match s.to_ascii_lowercase().as_str() {
        "q8_0" | "q8" => Mrt3WeightPrecision::Q8_0,
        "bf16" => Mrt3WeightPrecision::Bf16,
        "f32" => Mrt3WeightPrecision::F32,
        other => panic!("unsupported --precision {other:?} (expected q8_0, bf16, f32)"),
    }
}

/// Deterministic 48 kHz stereo musical chord progression (220 Hz A3 + 330 Hz E4 +
/// 440 Hz A4 / 261.63 Hz C4 + rhythmic percussive impulses every 0.5 s).
fn synthetic_chord_progression(num_frames: usize) -> Vec<f32> {
    let total_pairs = num_frames * MRT3_FRAME_SAMPLES;
    let mut pcm = Vec::with_capacity(total_pairs * 2);
    let sr = MRT3_SAMPLE_RATE as f64;
    let two_pi = std::f64::consts::TAU;
    let chords: [(f64, f64, f64); 4] = [
        (220.0, 329.6276, 440.0),      // Am
        (174.6141, 261.6256, 349.2282), // F
        (130.8128, 195.9977, 261.6256), // C
        (195.9977, 293.6648, 391.9954), // G
    ];
    for i in 0..total_pairs {
        let t = i as f64 / sr;
        let beat = (t * 2.0) as usize; // 120 BPM half-second beats
        let beat_phase = (t * 2.0) - beat as f64;
        let (f0, f1, f2) = chords[(beat / 2) % chords.len()];
        let env = (1.0 - (-beat_phase * 40.0).exp()) * (-beat_phase * 2.2).exp();
        let pad = 0.14 * (two_pi * f0 * t).sin()
            + 0.11 * (two_pi * f1 * t).sin()
            + 0.08 * (two_pi * f2 * t).sin();
        // Rhythmic impulse transient at the start of every beat (band-limited click + thump)
        let kick_env = (-beat_phase * 28.0).exp();
        let kick_f = 65.0 + 90.0 * (-beat_phase * 35.0).exp();
        let kick = 0.22 * kick_env * (two_pi * kick_f * beat_phase).sin();
        let l = (pad * (0.45 + 0.55 * env) + kick) as f32;
        let r = (0.14 * (two_pi * f0 * t + 0.3).sin() * (0.45 + 0.55 * env)
            + 0.11 * (two_pi * f1 * t - 0.25).sin() * (0.45 + 0.55 * env)
            + 0.08 * (two_pi * f2 * t + 0.5).sin() * (0.45 + 0.55 * env)
            + kick) as f32;
        pcm.push(l);
        pcm.push(r);
    }
    pcm
}

fn write_wav_pcm16_stereo(path: &Path, interleaved: &[f32], rate: u32) {
    assert_eq!(interleaved.len() % 2, 0);
    let data_bytes = interleaved
        .len()
        .checked_mul(2)
        .and_then(|n| u32::try_from(n).ok())
        .expect("WAV payload exceeds 4 GiB RIFF limit");
    let riff_len = data_bytes.checked_add(36).expect("WAV RIFF header length overflow");
    let mut b = Vec::with_capacity(44 + data_bytes as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&riff_len.to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&rate.to_le_bytes());
    b.extend_from_slice(&(rate * 4).to_le_bytes());
    b.extend_from_slice(&4u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_bytes.to_le_bytes());
    for &v in interleaved {
        let q = (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        b.extend_from_slice(&q.to_le_bytes());
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, b).unwrap();
}

struct AudioStats {
    rms: f64,
    peak: f64,
    non_finite: usize,
    clipped: usize,
    zcr: f64,
    e_low: f64,
    e_mid: f64,
    e_high: f64,
}

fn analyze_audio(interleaved: &[f32]) -> AudioStats {
    let mut sum_sq = 0.0f64;
    let mut peak = 0.0f64;
    let mut non_finite = 0usize;
    let mut clipped = 0usize;
    let mut zc = 0usize;
    let mut prev_l = 0.0f32;
    let n = interleaved.len();
    for (idx, &v) in interleaved.iter().enumerate() {
        if !v.is_finite() {
            non_finite += 1;
            continue;
        }
        let a = (v as f64).abs();
        if a > peak {
            peak = a;
        }
        if a >= 0.999 {
            clipped += 1;
        }
        sum_sq += (v as f64) * (v as f64);
        if idx % 2 == 0 {
            if idx > 0 && ((prev_l >= 0.0) != (v >= 0.0)) {
                zc += 1;
            }
            prev_l = v;
        }
    }
    let pairs = n / 2;
    let rms = (sum_sq / n.max(1) as f64).sqrt();
    let zcr = zc as f64 / pairs.max(1) as f64;
    // Simple Goertzel / DFT energy over representative low (60..250 Hz), mid (250..2000 Hz),
    // and high (2000..8000 Hz) probes on mono mixdown (up to 48000 samples = 1 s from interior).
    let start_pair = (pairs / 4).min(pairs.saturating_sub(48_000));
    let len_pair = (pairs - start_pair).min(48_000);
    let mono: Vec<f64> = (0..len_pair)
        .map(|i| {
            let p = (start_pair + i) * 2;
            0.5 * (interleaved[p] as f64 + interleaved[p + 1] as f64)
        })
        .collect();
    let band_energy = |freqs: &[f64]| -> f64 {
        if mono.is_empty() {
            return 0.0;
        }
        let mut total = 0.0;
        for &f in freqs {
            let w = std::f64::consts::TAU * f / MRT3_SAMPLE_RATE as f64;
            let (mut re, mut im) = (0.0, 0.0);
            for (i, &x) in mono.iter().enumerate() {
                let (s, c) = (w * i as f64).sin_cos();
                re += x * c;
                im -= x * s;
            }
            total += (re * re + im * im) / (mono.len() as f64 * mono.len() as f64);
        }
        total.sqrt()
    };
    let e_low = band_energy(&[65.0, 110.0, 130.81, 174.61, 196.0, 220.0]);
    let e_mid = band_energy(&[261.63, 329.63, 440.0, 660.0, 880.0, 1320.0]);
    let e_high = band_energy(&[2200.0, 3300.0, 4400.0, 6600.0]);
    AudioStats { rms, peak, non_finite, clipped, zcr, e_low, e_mid, e_high }
}

fn percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * pct / 100.0).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn summarize(label: &str, values: &[f64]) {
    let mut s = values.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let mean = s.iter().sum::<f64>() / s.len().max(1) as f64;
    println!(
        "  {label:14}: p50={:6.2} ms  p95={:6.2} ms  p99={:6.2} ms  max={:6.2} ms  mean={:6.2} ms",
        percentile(&s, 50.0),
        percentile(&s, 95.0),
        percentile(&s, 99.0),
        s.last().copied().unwrap_or(0.0),
        mean
    );
}

fn run_codec_audit(pipeline: &Mrt3Pipeline) {
    let weights = &pipeline.weights;
    println!("\n=== [STAGE: CODEC] Real-Weight SpectroStream Verification (CPU vs Metal GPU) ===");
    let mut enc = SpectroStreamEncoder::new(&weights.config, &weights.spectro_enc).unwrap();
    let computed_silent = enc.compute_silent_tokens_12(&weights.rvq).unwrap();
    println!("  Hardcoded SILENT_SPECTROSTREAM_TOKENS: {:?}", SILENT_SPECTROSTREAM_TOKENS);
    println!("  Computed  silence tokens (frame 1)   : {:?}", computed_silent);
    // Check steady-state silence across 15 consecutive zero frames (CPU vs GPU)
    enc.reset();
    let silence = vec![0.0f32; FRAME_FLOATS];
    let mut gpu_session = pipeline.new_session(1).unwrap();
    let silent_ctrl = Mrt3Control { forced_silence: true, temperature: 0.0, ..Mrt3Control::default() };
    for sf in 0..16 {
        let cpu_t8 = enc.encode_frame(&silence, &weights.rvq).unwrap();
        let gpu_out = gpu_session.step_frame(Some(&silence), &silent_ctrl).unwrap();
        if let Some(t8) = cpu_t8 {
            let gpu_t8: [u16; 8] = std::array::from_fn(|i| gpu_out.input_tokens[i] as u16);
            if sf <= 3 || sf == 8 || sf == 15 {
                let m8 = (0..8).filter(|&i| t8[i] == SILENT_SPECTROSTREAM_TOKENS[i]).count();
                let gpu_eq = gpu_t8 == t8;
                println!("  Silence frame {sf:2}: CPU 8-RVQ={t8:?} (hardcoded {m8}/8, GPU==CPU: {gpu_eq})");
            }
        }
    }

    // Compare CPU vs GPU SpectroStream encoder + decoder on 12 frames of real chord progression.
    let n_frames = 12usize;
    let input = synthetic_chord_progression(n_frames);
    let mut cpu_enc = SpectroStreamEncoder::new(&weights.config, &weights.spectro_enc).unwrap();
    let mut cpu_dec = SpectroStreamDecoder::new(&weights.config, &weights.spectro_dec).unwrap();
    let mut gpu_sess = pipeline.new_session(7).unwrap();
    let codec_backend = if gpu_sess.uses_gpu_codec() { "Metal BF16" } else { "CPU" };
    println!("  Session codec backend: {codec_backend}");
    let ctrl_greedy = Mrt3Control { temperature: 0.0, dad_alpha: 0.9, ..Mrt3Control::default() };
    let mut enc_tok_matches = 0usize;
    let mut enc_tok_total = 0usize;
    let mut dec_max_err = 0.0f32;
    let mut dec_non_finite = 0usize;
    let mut cpu_pcm = vec![0.0f32; FRAME_FLOATS];
    for m in 0..n_frames {
        let slice = &input[m * FRAME_FLOATS..(m + 1) * FRAME_FLOATS];
        let gpu_step = gpu_sess.step_frame(Some(slice), &ctrl_greedy).unwrap();
        let cpu_t8 = cpu_enc.encode_frame(slice, &weights.rvq).unwrap();
        if let Some(t8) = cpu_t8 {
            for i in 0..8 {
                enc_tok_total += 1;
                if gpu_step.input_tokens[i] == i32::from(t8[i]) {
                    enc_tok_matches += 1;
                }
            }
        }
        // Feed the exact same output_tokens through CPU decoder and compare to session output.
        let primed = cpu_dec.decode_frame(&gpu_step.output_tokens, &weights.rvq, &mut cpu_pcm).unwrap();
        if primed {
            for (&c, &g) in cpu_pcm.iter().zip(gpu_step.pcm_stereo.iter()) {
                if !c.is_finite() || !g.is_finite() {
                    dec_non_finite += 1;
                    continue;
                }
                dec_max_err = dec_max_err.max((c * MRT3_OUTPUT_GAIN - g).abs());
            }
        }
    }
    println!(
        "  REAL-WEIGHT {codec_backend} vs CPU CODEC PARITY ({n_frames} frames): encoder 8-RVQ token match={enc_tok_matches}/{enc_tok_total}, decoder max_abs_pcm_err={dec_max_err:.6}, non_finite={dec_non_finite}"
    );
    assert_eq!(dec_non_finite, 0, "codec audit produced non-finite decoded samples");
    assert!(dec_max_err < 1e-2, "codec decoder error {dec_max_err} exceeded 1e-2");
}

fn run_parity_audit(weights: &Mrt3Weights, engine: &std::sync::Arc<Mrt3GpuEngine>, precision: Mrt3WeightPrecision, frames: usize) {
    println!("\n=== [STAGE: PARITY] Real 2.3B Depthformer GPU vs CPU Reference ({precision:?}, {frames} frames) ===");
    let input_audio = synthetic_chord_progression(frames + 2);
    let mut enc = SpectroStreamEncoder::new(&weights.config, &weights.spectro_enc).unwrap();
    let mut enc_tokens: Vec<[i32; MRT3_INPUT_CODEC_CHANNELS]> = Vec::new();
    for m in 0..frames + 2 {
        let slice = &input_audio[m * FRAME_FLOATS..(m + 1) * FRAME_FLOATS];
        let tok = enc
            .encode_frame(slice, &weights.rvq)
            .unwrap()
            .map(|t| t.map(i32::from))
            .unwrap_or([-1; MRT3_INPUT_CODEC_CHANNELS]);
        enc_tokens.push(tok);
    }

    // Non-masked MuLan style tokens so B=2 Mirror CFG prompt and live-ref branches genuinely differ.
    let active_style: [i32; MRT3_MULAN_CHANNELS] = [12, 87, 341, 512, 77, 901, 234, 650, 19, 445, 789, 102];
    let mut slot = engine.checkout_slot().expect("GPU slot available");
    let mut cpu_state = DepthformerState::new(&weights.config, 42);
    let mut gpu_state = DepthformerState::new_device_resident(42);

    let mut total_tokens = 0usize;
    let mut exact_matches = 0usize;
    let mut global_max_err = 0.0f32;
    let mut global_sum_err = 0.0f64;
    let mut global_count = 0usize;
    let mut non_finite = 0usize;

    for f in 0..frames {
        // Test both B=1 (frames 0..frames-2) and B=2 Mirror CFG (last 2 frames) with active style prompt.
        let mirror_on = f >= frames.saturating_sub(2);
        let style = if mirror_on { active_style } else { [-1i32; MRT3_MULAN_CHANNELS] };
        let control = Mrt3Control {
            role: Mrt3Role::BassDrumsOther,
            style: if mirror_on { StyleInput::Tokens(active_style) } else { StyleInput::Masked },
            temperature: 0.0, // greedy
            dad_alpha: 0.9,
            mirror: Mrt3MirrorConfig {
                enabled: mirror_on,
                coarse_style: -0.5,
                fine_style: 0.25,
                cutoff: 3.0,
            },
            ..Mrt3Control::default()
        };
        let t_cpu0 = Instant::now();
        let mut cpu_trace = Vec::new();
        let cpu_tok = depthformer_step_traced(
            weights,
            &mut cpu_state,
            &enc_tokens[f],
            &style,
            &control,
            &SILENT_SPECTROSTREAM_TOKENS,
            Mrt3ExecMode::CpuOnly,
            Some(&mut cpu_trace),
        )
        .unwrap();
        let cpu_ms = t_cpu0.elapsed().as_secs_f64() * 1000.0;

        let t_gpu0 = Instant::now();
        let mut gpu_trace = Vec::new();
        let gpu_tok = slot
            .step(
                weights,
                &mut gpu_state,
                &enc_tokens[f],
                &style,
                &control,
                &SILENT_SPECTROSTREAM_TOKENS,
                Some(&mut gpu_trace),
            )
            .unwrap();
        let gpu_ms = t_gpu0.elapsed().as_secs_f64() * 1000.0;

        let mut frame_max_err = 0.0f32;
        let mut frame_matches = 0usize;
        for q in 0..MRT3_OUTPUT_CODEC_CHANNELS {
            total_tokens += 1;
            if cpu_tok[q] == gpu_tok[q] {
                exact_matches += 1;
                frame_matches += 1;
            }
            for (&a, &b) in gpu_trace[q].iter().zip(&cpu_trace[q]) {
                if !a.is_finite() || !b.is_finite() {
                    non_finite += 1;
                    continue;
                }
                let d = (a - b).abs();
                frame_max_err = frame_max_err.max(d);
                global_max_err = global_max_err.max(d);
                global_sum_err += d as f64;
                global_count += 1;
            }
        }
        println!(
            "  frame {f} (B={}): tokens match={frame_matches:2}/12  max_lp_err={frame_max_err:.6}  cpu={cpu_ms:7.1} ms  gpu={gpu_ms:6.2} ms  tok={:?}",
            1 + usize::from(mirror_on),
            gpu_tok
        );
        if frame_matches < MRT3_OUTPUT_CODEC_CHANNELS {
            println!("    CPU tok: {cpu_tok:?}");
            println!("    GPU tok: {gpu_tok:?}");
        }
    }
    let mean_err = global_sum_err / global_count.max(1) as f64;
    println!(
        "  PARITY SUMMARY ({precision:?}): greedy tokens {exact_matches}/{total_tokens}, max_abs_lp_err={global_max_err:.6}, mean_abs_lp_err={mean_err:.6}, non_finite={non_finite}"
    );
    assert_eq!(non_finite, 0, "depthformer parity produced non-finite log-probs");
    assert_eq!(exact_matches, total_tokens, "depthformer GPU vs CPU greedy token mismatch");
}

fn run_bench(pipeline: &Mrt3Pipeline, precision: Mrt3WeightPrecision, warmup: usize, bench_frames: usize) {
    println!("\n=== [STAGE: BENCH] Native Release Streaming Latency ({precision:?}, warmup={warmup}, frames={bench_frames}) ===");
    let total = warmup + bench_frames;
    let audio = synthetic_chord_progression(total);

    for (label, mirror_enabled) in [("B=1 (Normal)", false), ("B=2 (Mirror CFG)", true)] {
        let mut session = pipeline.new_session(123).unwrap();
        let codec_backend = if session.uses_gpu_codec() { "GPU" } else { "CPU" };
        let control = Mrt3Control {
            role: Mrt3Role::BassDrumsOther,
            style: StyleInput::Masked,
            temperature: 1.0,
            top_k: 30,
            dad_alpha: 0.9,
            mirror: Mrt3MirrorConfig {
                enabled: mirror_enabled,
                coarse_style: -0.5,
                fine_style: 0.25,
                cutoff: 3.0,
            },
            ..Mrt3Control::default()
        };
        let mut enc_v = Vec::with_capacity(bench_frames);
        let mut df_v = Vec::with_capacity(bench_frames);
        let mut dec_v = Vec::with_capacity(bench_frames);
        let mut tot_v = Vec::with_capacity(bench_frames);
        for f in 0..total {
            let frame = &audio[f * FRAME_FLOATS..(f + 1) * FRAME_FLOATS];
            let out = session.step_frame(Some(frame), &control).unwrap();
            if f >= warmup {
                enc_v.push(out.timings.encode_ms);
                df_v.push(out.timings.depthformer_ms);
                dec_v.push(out.timings.decode_ms);
                tot_v.push(out.timings.total_ms);
            }
        }
        println!("  --- {precision:?} {label} [codec={codec_backend}] ---");
        summarize("encode_ms", &enc_v);
        summarize("depthformer_ms", &df_v);
        summarize("decode_ms", &dec_v);
        summarize("total_ms", &tot_v);
    }
}

fn run_wav_render(pipeline: &Mrt3Pipeline, wav_seconds: usize, out_wav: &Path, seed: u64) {
    println!("\n=== [STAGE: WAV] Rendering {wav_seconds}s 48 kHz Stereo Accompaniment -> {} ===", out_wav.display());
    let num_frames = wav_seconds * MRT3_FRAME_RATE_HZ;
    let input = synthetic_chord_progression(num_frames);
    let control = Mrt3Control {
        role: Mrt3Role::BassDrumsOther,
        style: StyleInput::Masked,
        temperature: 1.0,
        top_k: 30,
        dad_alpha: 0.9,
        ..Mrt3Control::default()
    };
    let t0 = Instant::now();
    let pcm = pipeline
        .generate_offline(Some(&input), num_frames, &control, seed, &mut |_, _| Ok(()))
        .unwrap();
    let elapsed = t0.elapsed().as_secs_f64();
    write_wav_pcm16_stereo(out_wav, &pcm, MRT3_SAMPLE_RATE);
    let stats = analyze_audio(&pcm);
    let rtf = elapsed / wav_seconds as f64;
    println!(
        "  Rendered {} frames ({:.2}s audio) in {:.2}s (RTF={:.3}, {:.2} ms/frame)",
        num_frames,
        pcm.len() as f64 / (2.0 * MRT3_SAMPLE_RATE as f64),
        elapsed,
        rtf,
        elapsed * 1000.0 / num_frames as f64
    );
    println!(
        "  WAV metrics: rms={:.4} ({:.1} dBFS) peak={:.4} ({:.1} dBFS) non_finite={} clipped={} zcr={:.4} e_low={:.4} e_mid={:.4} e_high={:.4}",
        stats.rms,
        20.0 * stats.rms.max(1e-12).log10(),
        stats.peak,
        20.0 * stats.peak.max(1e-12).log10(),
        stats.non_finite,
        stats.clipped,
        stats.zcr,
        stats.e_low,
        stats.e_mid,
        stats.e_high
    );
    assert_eq!(stats.non_finite, 0, "rendered WAV contains non-finite samples");
    assert_eq!(stats.clipped, 0, "rendered WAV clipped");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let weights_dir = PathBuf::from(arg(&args, "--weights").expect("missing --weights DIR"));
    let precision = parse_precision(&arg(&args, "--precision").unwrap_or_else(|| "q8_0".into()));
    let stage = arg(&args, "--stage").unwrap_or_else(|| "all".into());
    assert!(
        matches!(stage.as_str(), "all" | "load" | "codec" | "parity" | "bench" | "wav"),
        "unsupported --stage {stage:?} (expected all|load|codec|parity|bench|wav)"
    );
    let parity_frames: usize = arg(&args, "--parity-frames").and_then(|s| s.parse().ok()).unwrap_or(5);
    let warmup: usize = arg(&args, "--warmup").and_then(|s| s.parse().ok()).unwrap_or(10);
    let bench_frames: usize = arg(&args, "--bench-frames").and_then(|s| s.parse().ok()).unwrap_or(60);
    let wav_seconds: usize = arg(&args, "--wav-seconds").and_then(|s| s.parse().ok()).unwrap_or(8);
    let seed: u64 = arg(&args, "--seed").and_then(|s| s.parse().ok()).unwrap_or(42);
    let out_wav = arg(&args, "--out-wav").map(PathBuf::from);
    if stage == "all" || stage == "parity" {
        assert!(parity_frames > 0, "--parity-frames must be > 0");
    }
    if stage == "all" || stage == "bench" {
        assert!(bench_frames > 0, "--bench-frames must be > 0");
    }
    if stage == "wav" || (stage == "all" && out_wav.is_some()) {
        assert!(wav_seconds > 0, "--wav-seconds must be > 0");
    }

    let ckpt_path = weights_dir.join("checkpoints/mrt3_base.safetensors");
    let enc_path = weights_dir.join("resources/spectrostream/encoder.safetensors");

    println!("=== [STAGE: LOAD] Loading MRT3 Base ({precision:?}) ===");
    println!("  checkpoint: {}", ckpt_path.display());
    println!("  encoder   : {}", enc_path.display());
    let t0 = Instant::now();
    let mut last_p = 0.0f64;
    let mut monotonic = true;
    let mut progress_ticks = 0usize;
    let weights = Mrt3Weights::load_safetensors(&ckpt_path, &enc_path, precision, &mut |_, p| {
        if p + 1e-12 < last_p {
            monotonic = false;
        }
        last_p = p;
        progress_ticks += 1;
    })
    .unwrap_or_else(|e| panic!("Mrt3Weights::load_safetensors failed: {e}"));
    let load_s = t0.elapsed().as_secs_f64();
    println!("  Loaded in {load_s:.2} s (ticks={progress_ticks}, final_progress={last_p:.4}, monotonic={monotonic})");
    assert!(monotonic, "load progress was not monotonic");

    let pipeline = Mrt3Pipeline::from_weights(weights).unwrap();
    if stage == "all" || stage == "parity" {
        let t_eng = Instant::now();
        let engine = Mrt3GpuEngine::try_new(&pipeline.weights).unwrap().expect("GPU engine");
        println!(
            "  Mrt3GpuEngine::try_new() compiled + uploaded in {:.2} s (has_codec={})",
            t_eng.elapsed().as_secs_f64(),
            engine.has_codec()
        );
        run_parity_audit(&pipeline.weights, &engine, precision, parity_frames);
        drop(engine);
    }
    if stage == "load" || stage == "all" || stage == "codec" || stage == "bench" || stage == "wav" {
        let t1 = Instant::now();
        let gpu_ready = pipeline.prepare_device().unwrap();
        let compile_s = t1.elapsed().as_secs_f64();
        println!(
            "  prepare_device() = {gpu_ready} (has_gpu_codec={}) in {compile_s:.2} s",
            pipeline.has_gpu_codec()
        );
        assert!(gpu_ready, "expected compiled Metal/CUDA GPU engine for real-weight benchmark");
    }
    if stage == "all" || stage == "codec" {
        run_codec_audit(&pipeline);
    }
    if stage == "all" || stage == "bench" {
        run_bench(&pipeline, precision, warmup, bench_frames);
    }
    if stage == "all" || stage == "wav" {
        if let Some(ref wav_path) = out_wav {
            run_wav_render(&pipeline, wav_seconds, wav_path, seed);
        }
    }
}
