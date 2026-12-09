#![forbid(unsafe_code)]

use super::*;
use crate::backend::{DeviceRuntime, GraphDevice};
use crate::mrt3::depthformer::depthformer_step_traced;
use crate::mrt3::pipeline::Mrt3Pipeline;
use crate::mrt3::{ops, Mrt3Config, Mrt3ExecMode, Mrt3WeightPrecision as Precision, StyleInput, MRT3_FRAME_SAMPLES};

fn check_rope() {
    for width in [16, 32, 64] {
        let input: Vec<f32> = (0..width).map(|i| (i as f32 * 0.41).sin()).collect();
        for pos in [0, 1, 7, 1000, 100_000] {
            let mut reference = input.clone();
            ops::rope_half_split(&mut reference, 1, width, pos, 10000.0);
            let matrix = build_rope_matrix(width, pos, 10000.0);
            for (row, want) in matrix.chunks_exact(width).zip(reference) {
                assert!((ops::dot(row, &input) - want).abs() < 1e-6, "RoPE width={width} pos={pos}");
            }
        }
    }
}

const PARITY_TOLERANCE: f32 = 1e-3;
// CUDA BF16 rounds F32 activations to BF16 (step ~7.8e-3 relative): a 1-ULP F32
// difference across a BF16 midpoint shifts one activation by a full BF16 ULP (~1e-2 at logits).
const CUDA_BF16_PARITY_TOLERANCE: f32 = 2e-2;

fn level_error(actual: &[f32], expected: &[f32]) -> f32 {
    assert_eq!(actual.len(), expected.len());
    actual.iter().zip(expected).fold(0.0, |max, (x, y)| {
        let delta = (x - y).abs();
        assert!(delta.is_finite(), "nonfinite guided log-probability");
        delta.max(max)
    })
}

fn check_activation_drift(
    w: &Mrt3Weights,
    input: &[i32; 8],
    style: &[i32; 12],
    control: &Mrt3Control,
    actual: &[u16; LEVELS],
    trace: &[Vec<f32>],
) {
    let mut full = Vec::new();
    let tokens = depthformer_step_traced(
        w,
        &mut DepthformerState::new(&w.config, 17),
        input,
        style,
        control,
        &[0; LEVELS],
        Mrt3ExecMode::CpuOnly,
        Some(&mut full),
    )
    .unwrap();
    // The distributions at the first differing token still share an autoregressive prefix.
    let first_difference = (0..LEVELS).find(|&q| actual[q] != tokens[q]);
    let levels = first_difference.map_or(LEVELS, |q| q + 1);
    let max_err = (0..levels).map(|q| level_error(&trace[q], &full[q])).fold(0.0, f32::max);
    eprintln!("MRT3 CUDA BF16 vs F32 activations: frame 0, {levels} levels, first differing level {first_difference:?}, max_err={max_err:.6}");
    assert!(max_err < 0.01, "CUDA BF16 activation drift {max_err}");
}

fn parity(
    w: &Mrt3Weights,
    engine: &Arc<Mrt3GpuEngine>,
    reference: Mrt3ExecMode,
    interleave: bool,
) -> std::result::Result<f32, String> {
    let tolerance = if reference == Mrt3ExecMode::CpuBf16Inputs { CUDA_BF16_PARITY_TOLERANCE } else { PARITY_TOLERANCE };
    let mut max_error = 0.0f32;
    let mut first_failure = None;
    let mut token_mismatches = 0;
    let c = &w.config;
    let frames = c.max_past_horizon + 3;
    let mut slot = engine.checkout_slot().unwrap();
    let mut other = engine.checkout_slot().unwrap();
    assert!(engine.checkout_slot().is_none());
    let mut cpu = DepthformerState::new(c, 17);
    let mut gpu = DepthformerState::new_device_resident(17);
    let mut other_gpu = DepthformerState::new_device_resident(9);
    let mut other_cpu = DepthformerState::new(c, 9);
    let style = [3, -1, 7, 0, 31, 5, -1, 12, 9, 1, 2, 30];
    let mut first = Vec::new();
    for frame in 0..frames {
        let input = std::array::from_fn(|h| ((frame * 5 + h * 3) % 32) as i32);
        let control = Mrt3Control {
            temperature: 0.0,
            dad_alpha: 0.85,
            mirror: Mrt3MirrorConfig {
                enabled: (2..4).contains(&frame) || frame == frames - 2,
                coarse_style: -0.5,
                fine_style: 0.3,
                cutoff: 2.5,
            },
            ..Default::default()
        };
        let (mut expected, mut got) = (Vec::new(), Vec::new());
        let target = depthformer_step_traced(
            w,
            &mut cpu,
            &input,
            &style,
            &control,
            &[0; LEVELS],
            reference,
            Some(&mut expected),
        )
        .unwrap();
        let actual = slot.step(w, &mut gpu, &input, &style, &control, &[0; LEVELS], Some(&mut got)).unwrap();
        assert_eq!(got.len(), LEVELS);
        assert_eq!(expected.len(), LEVELS);
        if frame == 0 && reference == Mrt3ExecMode::CpuBf16Inputs {
            check_activation_drift(w, &input, &style, &control, &actual, &got);
        }
        for (q, (a, b)) in got.iter().zip(&expected).enumerate() {
            assert_eq!(a.len(), c.codec_codebook);
            let error = level_error(a, b);
            max_error = max_error.max(error);
            token_mismatches += usize::from(actual[q] != target[q]);
            if first_failure.is_none() && (actual[q] != target[q] || error >= tolerance) {
                first_failure = Some(format!("frame {frame}, level {q}: CPU token {}, GPU token {}, log-prob error {error:.6} (limit {tolerance})", target[q], actual[q]));
            }
        }
        first.push((input, control, actual, got));
        if interleave && frame <= 2 {
            let ctrl = Mrt3Control { temperature: 0.0, ..Default::default() };
            let reference =
                depthformer_step_traced(w, &mut other_cpu, &[-1; 8], &[1; 12], &ctrl, &[0; 12], reference, None)
                    .unwrap();
            assert_eq!(other.step(w, &mut other_gpu, &[-1; 8], &[1; 12], &ctrl, &[0; 12], None).unwrap(), reference);
        }
    }
    drop(other);
    assert!(engine.checkout_slot().is_some());
    gpu.reset(17);
    for (input, control, tokens, trace) in first {
        let mut replay = Vec::new();
        assert_eq!(slot.step(w, &mut gpu, &input, &style, &control, &[0; 12], Some(&mut replay)).unwrap(), tokens);
        assert_eq!(replay, trace, "reset replays all guided distributions");
    }
    if let Some(first) = first_failure {
        return Err(format!("{first}; over {frames} frames: max error {max_error:.6}, {token_mismatches} mismatched tokens"));
    }
    Ok(max_error)
}

fn max_abs_diff(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).fold(0.0f32, |m, (x, y)| {
        let d = (x - y).abs();
        assert!(d.is_finite(), "non-finite sample difference");
        m.max(d)
    })
}

fn pipeline_parity(device_available: bool, expect_gpu_codec: bool) {
    let mut p = Mrt3Pipeline::from_synthetic_test(Mrt3Config::tiny_test(), Precision::F32, 21).unwrap();
    assert_eq!(p.prepare_device().unwrap(), device_available);
    assert_eq!(p.has_gpu_codec(), expect_gpu_codec);
    // A failing StyleConditioner must error BEFORE mutating STFT/GPU encoder state.
    struct FailOnPreset;
    impl crate::mrt3::style::StyleConditioner for FailOnPreset {
        fn resolve(&self, input: &StyleInput) -> Result<crate::mrt3::style::StyleResolution> {
            match input {
                StyleInput::Preset(s) if s == "fail" => Err(crate::DiffusionError::model("injected style failure")),
                StyleInput::Tokens(t) => Ok(crate::mrt3::style::StyleResolution {
                    tokens: *t,
                    resolved_preset: None,
                    warning: None,
                }),
                _ => Ok(crate::mrt3::style::StyleResolution {
                    tokens: [-1; 12],
                    resolved_preset: None,
                    warning: None,
                }),
            }
        }
    }
    p.style = std::sync::Arc::new(FailOnPreset);
    let mut auto = p.new_session(7).unwrap();
    assert_eq!(auto.uses_gpu_codec(), expect_gpu_codec);
    let ctrl =
        Mrt3Control { temperature: 0.0, dad_alpha: 0.85, style: StyleInput::Tokens([4; 12]), ..Default::default() };
    // Run 12 offline frames (> 8-frame causal offset) so offline GPU encoder tokens visibly condition output.
    let pcm_12: Vec<_> = (0..12 * MRT3_FRAME_SAMPLES * 2).map(|i| 0.3 * (i as f32 * 0.05).sin()).collect();
    let pcm = &pcm_12[..MRT3_FRAME_SAMPLES * 2];
    let offline = p.generate_offline(Some(&pcm_12), 12, &ctrl, 7, &mut |_, _| Ok(())).unwrap();
    let bad_ctrl = Mrt3Control { style: StyleInput::Preset("fail".into()), ..ctrl.clone() };
    assert!(auto.step_frame(Some(pcm), &bad_ctrl).is_err(), "style failure must fail closed before mutating state");
    p.exec = Mrt3ExecMode::CpuOnly;
    assert!(!p.prepare_device().unwrap());
    let cpu_offline = p.generate_offline(Some(&pcm_12), 12, &ctrl, 7, &mut |_, _| Ok(())).unwrap();
    let offline_err = max_abs_diff(&offline, &cpu_offline);
    assert!(offline_err < 5e-4, "GPU vs CPU offline 12-frame audio err {offline_err}");
    let mut cpu = p.new_session(7).unwrap();
    let mut first_auto = Vec::new();
    for frame in 0..6 {
        let a = auto.step_frame(Some(pcm), &ctrl).unwrap();
        let b = cpu.step_frame(Some(pcm), &ctrl).unwrap();
        assert_eq!(a.input_tokens, b.input_tokens, "frame {frame}: encoder tokens");
        assert_eq!(a.output_tokens, b.output_tokens, "frame {frame}: depthformer tokens");
        let err = max_abs_diff(&a.pcm_stereo, &b.pcm_stereo);
        assert!(err < 1e-4, "frame {frame}: GPU vs CPU decoded audio err {err}");
        first_auto.push((a.input_tokens, a.output_tokens, a.pcm_stereo));
    }
    auto.reset(7);
    for (frame, (want_in, want_out, want_pcm)) in first_auto.into_iter().enumerate() {
        let r = auto.step_frame(Some(pcm), &ctrl).unwrap();
        assert_eq!(r.input_tokens, want_in, "reset replay frame {frame} input_tokens");
        assert_eq!(r.output_tokens, want_out, "reset replay frame {frame} output_tokens");
        assert_eq!(r.pcm_stereo, want_pcm, "reset replay frame {frame} pcm_stereo");
    }
    // Public slot isolation, drop-cleanup, and short-slice rejection without terminating the shared worker.
    if expect_gpu_codec {
        let w = Mrt3Weights::synthetic_for_test(&Mrt3Config::tiny_test(), Precision::F32, 21).unwrap();
        let engine = Mrt3GpuEngine::try_new(&w).unwrap().expect("engine");
        assert!(engine.has_codec());
        let spec_a = vec![0.25f32; crate::mrt3::fft::FRAME_SPEC_FLOATS];
        let spec_b = vec![-0.35f32; crate::mrt3::fft::FRAME_SPEC_FLOATS];
        let mut s0 = engine.checkout_slot().expect("slot 0");
        let mut s1 = engine.checkout_slot().expect("slot 1");
        assert!(s0.encode_latent(&[0.0; 16]).is_err(), "short STFT must fail closed");
        assert!(s0.decode_spec(&[0.0; 2]).is_err(), "short latent must fail closed");
        let fresh_s0 = s0.encode_latent(&spec_a).unwrap();
        let _dirty_s0 = s0.encode_latent(&spec_a).unwrap();
        let s1_step0 = s1.encode_latent(&spec_b).unwrap();
        drop(s0);
        // Reacquire slot 0 directly without calling reset_codec(): ReleaseSlot must lazily zero its state!
        let mut s0_re = engine.checkout_slot().expect("reacquired slot 0");
        let re_first = s0_re.encode_latent(&spec_a).unwrap();
        assert_eq!(re_first, fresh_s0, "reacquired public slot must not inherit previous caller's codec history");
        let s1_step1 = s1.encode_latent(&spec_b).unwrap();
        assert_ne!(s1_step1, s1_step0, "slot 1 history must remain intact while slot 0 resets");
    }
    // Non-default channel_recombo_block=5 and one-tap conv_kernel=(1, 3) (zero-length history leaves).
    let custom_cfg = Mrt3Config { channel_recombo_block: 5, conv_kernel: (1, 3), ..Mrt3Config::tiny_test() };
    let mut pc = Mrt3Pipeline::from_synthetic_test(custom_cfg, Precision::F32, 41).unwrap();
    assert_eq!(pc.prepare_device().unwrap(), device_available);
    assert_eq!(pc.has_gpu_codec(), expect_gpu_codec);
    let mut auto_c = pc.new_session(7).unwrap();
    pc.exec = Mrt3ExecMode::CpuOnly;
    let mut cpu_c = pc.new_session(7).unwrap();
    for frame in 0..4 {
        let a = auto_c.step_frame(Some(pcm), &ctrl).unwrap();
        let b = cpu_c.step_frame(Some(pcm), &ctrl).unwrap();
        assert_eq!(a.input_tokens, b.input_tokens, "custom-cfg frame {frame}: encoder tokens");
        let err = max_abs_diff(&a.pcm_stereo, &b.pcm_stereo);
        assert!(err < 1e-4, "custom-cfg frame {frame}: GPU vs CPU decoded audio err {err}");
    }
    // Also test shared stereo conv banks (n_bank = 1, groups = 2), matching the real checkpoint!
    let mut shared_w = Mrt3Weights::synthetic_for_test(&Mrt3Config::tiny_test(), Precision::F32, 21).unwrap();
    let mirror_bank = |c: &mut std::sync::Arc<crate::mrt3::conv_stream::Conv2dWeights>| {
        if c.groups > 1 {
            let mut copy = (**c).clone();
            let kg = copy.kernel.len() / copy.groups;
            let bg = copy.bias.len() / copy.groups;
            for g in 1..copy.groups {
                copy.kernel.copy_within(0..kg, g * kg);
                copy.bias.copy_within(0..bg, g * bg);
            }
            *c = std::sync::Arc::new(copy);
        }
    };
    mirror_bank(&mut shared_w.spectro_enc.base_conv_first);
    for s in &mut shared_w.spectro_enc.stages {
        mirror_bank(&mut s.conv_3x3);
        mirror_bank(&mut s.conv_a);
        if let Some(sc) = &mut s.shortcut {
            mirror_bank(sc);
        }
    }
    for s in &mut shared_w.spectro_dec.stages {
        mirror_bank(&mut s.conv_t);
        mirror_bank(&mut s.conv_3x3);
        if let Some(sc) = &mut s.shortcut {
            mirror_bank(sc);
        }
    }
    mirror_bank(&mut shared_w.spectro_dec.base_conv_last);
    let mut ps = Mrt3Pipeline::from_weights(shared_w).unwrap();
    assert_eq!(ps.prepare_device().unwrap(), device_available);
    let mut auto_s = ps.new_session(7).unwrap();
    ps.exec = Mrt3ExecMode::CpuOnly;
    let mut cpu_s = ps.new_session(7).unwrap();
    for frame in 0..6 {
        let a = auto_s.step_frame(Some(&pcm), &ctrl).unwrap();
        let b = cpu_s.step_frame(Some(&pcm), &ctrl).unwrap();
        assert_eq!(a.input_tokens, b.input_tokens, "shared-bank frame {frame}: encoder tokens");
        assert_eq!(a.output_tokens, b.output_tokens, "shared-bank frame {frame}: depthformer tokens");
        let err = max_abs_diff(&a.pcm_stereo, &b.pcm_stereo);
        assert!(err < 1e-4, "shared-bank frame {frame}: GPU vs CPU decoded audio err {err}");
    }
    // Also test full base() SpectroStream dimensions (enc=32, dec=64, k=7x7, rvq_dim=256) with tiny Depthformer!
    let base_codec_cfg = Mrt3Config {
        enc_base_depth: 32,
        dec_base_depth: 64,
        conv_kernel: (7, 7),
        rvq_dim: 256,
        ..Mrt3Config::tiny_test()
    };
    let mut base_codec_w = Mrt3Weights::synthetic_for_test(&base_codec_cfg, Precision::F32, 31).unwrap();
    mirror_bank(&mut base_codec_w.spectro_enc.base_conv_first);
    for s in &mut base_codec_w.spectro_enc.stages {
        mirror_bank(&mut s.conv_3x3);
        mirror_bank(&mut s.conv_a);
        if let Some(sc) = &mut s.shortcut { mirror_bank(sc); }
    }
    for s in &mut base_codec_w.spectro_dec.stages {
        mirror_bank(&mut s.conv_t);
        mirror_bank(&mut s.conv_3x3);
        if let Some(sc) = &mut s.shortcut { mirror_bank(sc); }
    }
    mirror_bank(&mut base_codec_w.spectro_dec.base_conv_last);
    let mut pb = Mrt3Pipeline::from_weights(base_codec_w).unwrap();
    assert_eq!(pb.prepare_device().unwrap(), device_available);
    let mut auto_b = pb.new_session(7).unwrap();
    pb.exec = Mrt3ExecMode::CpuOnly;
    let mut cpu_b = pb.new_session(7).unwrap();
    for frame in 0..4 {
        let a = auto_b.step_frame(Some(&pcm), &ctrl).unwrap();
        let b = cpu_b.step_frame(Some(&pcm), &ctrl).unwrap();
        assert_eq!(a.input_tokens, b.input_tokens, "base-codec frame {frame}: encoder tokens");
        let err = max_abs_diff(&a.pcm_stereo, &b.pcm_stereo);
        assert!(err < 1e-3, "base-codec frame {frame}: GPU vs CPU decoded audio err {err}");
    }
    // Regression guard: real trained decoder activations exceed f16::MAX (65,504) before stage 6.
    // Confirm BF16 conv GEMM keeps full f32 dynamic range with zero NaNs and tight CPU parity.
    let mut hot_w = Mrt3Weights::synthetic_for_test(&base_codec_cfg, Precision::F32, 31).unwrap();
    {
        let mut s5 = (*hot_w.spectro_dec.stages[5].conv_3x3).clone();
        s5.bias.fill(150_000.0);
        hot_w.spectro_dec.stages[5].conv_3x3 = std::sync::Arc::new(s5);
        let mut last = (*hot_w.spectro_dec.base_conv_last).clone();
        for v in &mut last.kernel {
            *v *= 1e-5;
        }
        hot_w.spectro_dec.base_conv_last = std::sync::Arc::new(last);
    }
    let mut ph = Mrt3Pipeline::from_weights(hot_w).unwrap();
    assert_eq!(ph.prepare_device().unwrap(), device_available);
    assert_eq!(ph.has_gpu_codec(), expect_gpu_codec);
    let mut auto_h = ph.new_session(7).unwrap();
    assert_eq!(auto_h.uses_gpu_codec(), expect_gpu_codec);
    ph.exec = Mrt3ExecMode::CpuOnly;
    let mut cpu_h = ph.new_session(7).unwrap();
    for frame in 0..3 {
        let a = auto_h.step_frame(Some(pcm), &ctrl).unwrap();
        let b = cpu_h.step_frame(Some(pcm), &ctrl).unwrap();
        assert!(a.pcm_stereo.iter().all(|v| v.is_finite()), "hot-act frame {frame}: non-finite GPU PCM");
        let peak = b.pcm_stereo.iter().map(|v| v.abs()).fold(1.0f32, f32::max);
        let rel = max_abs_diff(&a.pcm_stereo, &b.pcm_stereo) / peak;
        assert!(rel < 2e-2, "hot-act frame {frame}: GPU vs CPU relative err {rel} (peak {peak})");
    }
}

#[test]
fn gpu_accel_matches_cpu_reference_tiny_weights() {
    check_rope();
    let device = DeviceRuntime::new().map(|rt| {
        let bf16 = !matches!(&rt, DeviceRuntime::Metal(m) if !m.features().has_bfloat);
        (rt.device(), bf16)
    });
    let expect_gpu_codec = matches!(device, Ok((GraphDevice::Metal, true)));
    let tiny = Mrt3Config::tiny_test();
    let aligned = Mrt3Config {
        mulan_embed_dim: 256,
        d_model: 256,
        ffn_dim: 256,
        num_heads: 4,
        d_head: 64,
        depth_d_model: 256,
        depth_ffn_dim: 256,
        depth_num_heads: 4,
        depth_d_head: 64,
        ..tiny.clone()
    };
    let mut failures = Vec::new();
    for (cfg, prec) in
        [(&tiny, Precision::F32), (&tiny, Precision::Bf16), (&tiny, Precision::Q8_0), (&aligned, Precision::Q8_0)]
    {
        let w = Mrt3Weights::synthetic_for_test(cfg, prec, 21).unwrap();
        let engine = Mrt3GpuEngine::try_new(&w);
        let Ok(&(dev, bf16)) = device.as_ref() else {
            if std::env::var_os("MAKEPAD_AI_GRAPH_BACKEND").is_some() {
                assert!(engine.is_err(), "pinned device error must propagate");
                panic!("parity requires the requested GPU: {}", device.as_ref().unwrap_err());
            }
            assert!(engine.unwrap().is_none(), "unavailable device");
            break;
        };
        let engine = engine.unwrap();
        if (prec == Precision::Bf16 && !bf16)
            || (prec == Precision::Q8_0 && dev == GraphDevice::Cuda && cfg.d_model % 256 != 0)
        {
            assert!(engine.is_none(), "unsupported precision or shape");
            continue;
        }
        let reference = if prec == Precision::Bf16 && dev == GraphDevice::Cuda {
            Mrt3ExecMode::CpuBf16Inputs
        } else {
            Mrt3ExecMode::CpuOnly
        };
        let result =
            parity(&w, &engine.expect("compatible GPU must run the graphs"), reference, prec == Precision::F32);
        match result {
            Ok(error) => {
                eprintln!("MRT3 {dev:?} {prec:?} d_model={} max guided log-prob error={error:.6}", cfg.d_model)
            }
            Err(error) => failures.push(format!("{dev:?} {prec:?} d_model={}: {error}", cfg.d_model)),
        }
    }
    pipeline_parity(device.is_ok(), expect_gpu_codec);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
