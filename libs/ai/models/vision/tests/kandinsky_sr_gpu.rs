//! The Kandinsky ImageSR device path (`kandinsky_sr_model`, `kandinsky_sr_modules`) on CUDA or Metal
//! against the plain CPU oracle (`kandinsky_sr_ref`) and closed forms of plan 2.2, with the thresholds of
//! plan 7.1. Synthetic fixed-seed weights only: the small model (dim 256 as 2 heads of 128, ff 512, 2
//! blocks, a 4x4 grid) is written to a temporary safetensors file and mapped through `KsrWeights`. Built
//! with the oracle (`--features validate`, plus `cuda` on Linux and Windows); it needs a device.
//!
//! `rel err` is `max |got - want| / max |want|`; `rel RMS err` is `|got - want|_2 / |want|_2`.
#![cfg(all(
    feature = "validate",
    any(all(any(target_os = "linux", target_os = "windows"), feature = "cuda"), target_os = "macos")
))]

use makepad_ai_common::gpu::{
    gpu_add_cols_broadcast, gpu_attention_packed, gpu_device_available, gpu_download, gpu_gated_residual_mod,
    gpu_gelu_erf, gpu_layer_norm_mod, gpu_upload, GpuTensor,
};
use makepad_ai_loader::WeightOwner;
use makepad_ai_vision::kandinsky_sr::{
    KsrConfig, KsrScale, KsrTimestep, KSR_HEAD_DIM, KSR_LN_EPS, KSR_PATCH_VEC, KSR_RMS_EPS, KSR_STEPS,
};
use makepad_ai_vision::kandinsky_sr_model::{ksr_block, ksr_predict, ksr_step, KsrTransformer, KsrWeights};
use makepad_ai_vision::kandinsky_sr_modules::{ksr_rope_tables, KsrHeadNorm, KsrLinear, KsrRope};
use makepad_ai_vision::kandinsky_sr_ref::{
    bf16_rne, gelu_erf, ref_block, ref_forward, KsrOperands, RefConfig, RefRope, RefSynthetic, RefWeights,
};
use makepad_ai_vision::DiffusionError;
use std::path::PathBuf;

const SMALL: KsrConfig = KsrConfig::SMALL;

fn oracle_config(cfg: &KsrConfig) -> RefConfig {
    RefConfig { dim: cfg.dim, ff: cfg.ff, blocks: cfg.blocks, heads: cfg.heads(), grid: cfg.grid, time_dim: cfg.time_dim }
}

/// Uniform in [-1, 1) from a fixed xorshift seed.
fn values(seed: u64, len: usize, scale: f32) -> Vec<f32> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            ((state >> 40) as f32 / (1u64 << 23) as f32 - 1.0) * scale
        })
        .collect()
}

fn upload(values: &[f32], rows: usize, cols: usize) -> GpuTensor {
    gpu_upload(values, rows, cols).unwrap()
}

fn download(tensor: &GpuTensor) -> Vec<f32> {
    gpu_download(tensor).unwrap()
}

fn rel_err(got: &[f32], want: &[f64]) -> f64 {
    assert_eq!(got.len(), want.len());
    let err = got.iter().zip(want).map(|(&g, &w)| (g as f64 - w).abs()).fold(0.0, f64::max);
    err / want.iter().map(|w| w.abs()).fold(0.0, f64::max)
}

fn cosine(got: &[f32], want: &[f64]) -> f64 {
    assert_eq!(got.len(), want.len());
    let dot: f64 = got.iter().zip(want).map(|(&g, &w)| g as f64 * w).sum();
    let gg: f64 = got.iter().map(|&g| g as f64 * g as f64).sum();
    let ww: f64 = want.iter().map(|w| w * w).sum();
    dot / (gg.sqrt() * ww.sqrt())
}

fn rel_rms_err(got: &[f32], want: &[f64]) -> f64 {
    assert_eq!(got.len(), want.len());
    let err: f64 = got.iter().zip(want).map(|(&g, &w)| (g as f64 - w).powi(2)).sum();
    (err / want.iter().map(|w| w * w).sum::<f64>()).sqrt()
}

fn wide(values: &[f32]) -> Vec<f64> {
    values.iter().map(|&v| v as f64).collect()
}

fn needs_device() {
    assert!(gpu_device_available(), "this test needs a CUDA or Metal device");
}

/// `LN(x)` without affine, eps [`KSR_LN_EPS`], in f64.
fn layer_norm(row: &[f32]) -> Vec<f64> {
    let n = row.len() as f64;
    let mean = row.iter().map(|&v| v as f64).sum::<f64>() / n;
    let var = row.iter().map(|&v| (v as f64 - mean).powi(2)).sum::<f64>() / n;
    let inv = 1.0 / (var + KSR_LN_EPS as f64).sqrt();
    row.iter().map(|&v| (v as f64 - mean) * inv).collect()
}

#[test]
fn ksr_ln_mod() {
    needs_device();
    let (rows, dim) = (37, SMALL.dim);
    let mut x = values(11, rows * dim, 3.0);
    // A row with a large common offset: the mean must come out before the variance.
    x[..dim].iter_mut().for_each(|v| *v += 40.0);
    let mods = values(12, 6 * dim, 0.5);
    let xt = upload(&x, rows, dim);
    let mt = upload(&mods, 1, 6 * dim);
    // Attention (shift 0, scale dim) and feed-forward (shift 3*dim, scale 4*dim) offsets.
    for (shift, scale) in [(0, dim), (3 * dim, 4 * dim)] {
        let got = download(&gpu_layer_norm_mod(&xt, &mt, scale, shift, KSR_LN_EPS).unwrap());
        let mut want = Vec::with_capacity(rows * dim);
        for row in x.chunks_exact(dim) {
            for (c, n) in layer_norm(row).into_iter().enumerate() {
                want.push(n * (1.0 + mods[scale + c] as f64) + mods[shift + c] as f64);
            }
        }
        let err = rel_err(&got, &want);
        println!("ksr_ln_mod shift {shift} scale {scale}: rel err {err:.3e}");
        assert!(err <= 1e-5, "ksr_ln_mod rel err {err:e}");
    }
}

#[test]
fn ksr_rms_head() {
    needs_device();
    let (rows, dim) = (19, SMALL.dim);
    let mut x = values(21, rows * dim, 2.0);
    // A head of tiny values, where eps = f32::EPSILON is a large part of the mean square.
    x[..KSR_HEAD_DIM].iter_mut().for_each(|v| *v *= 3e-4);
    let gain: Vec<f32> = values(22, KSR_HEAD_DIM, 0.5).into_iter().map(|g| bf16_rne(1.0 + g)).collect();
    let owner = WeightOwner::new("ksr-rms-head-test");
    let norm = KsrHeadNorm { key: "query_norm", gain: &gain };
    let got = download(&norm.forward(&upload(&x, rows, dim), &owner).unwrap());
    let mut want = Vec::with_capacity(x.len());
    for head in x.chunks_exact(KSR_HEAD_DIM) {
        let mean_square = head.iter().map(|&v| (v as f64).powi(2)).sum::<f64>() / KSR_HEAD_DIM as f64;
        let inv = 1.0 / (mean_square + KSR_RMS_EPS as f64).sqrt();
        want.extend(head.iter().zip(&gain).map(|(&v, &g)| v as f64 * inv * g as f64));
    }
    let err = rel_err(&got, &want);
    let tiny = rel_err(&got[..KSR_HEAD_DIM], &want[..KSR_HEAD_DIM]);
    println!("ksr_rms_head: rel err {err:.3e}, tiny head {tiny:.3e}");
    assert!(err <= 1e-5, "ksr_rms_head rel err {err:e}");
    assert!(tiny <= 1e-5, "ksr_rms_head tiny head rel err {tiny:e}");
}

#[test]
fn ksr_gelu_is_erf() {
    needs_device();
    let n = 12_001;
    let x: Vec<f32> = (0..n).map(|i| -6.0 + 12.0 * i as f32 / (n - 1) as f32).collect();
    let got = download(&gpu_gelu_erf(&upload(&x, 1, n)).unwrap());
    // The oracle's erf GELU, pinned at Phi(1), Phi(-1) and 0.5 * Phi(0.5).
    assert!((gelu_erf(1.0) as f64 - 0.841_344_746_068_542_9).abs() <= 1e-7);
    assert!((gelu_erf(-1.0) as f64 + 0.158_655_253_931_457_05).abs() <= 1e-7);
    assert!((gelu_erf(0.5) as f64 - 0.345_731_230_637_006_6).abs() <= 1e-7);
    let erf_err = x.iter().zip(&got).map(|(&x, &g)| (g as f64 - gelu_erf(x) as f64).abs()).fold(0.0, f64::max);
    // The tanh form misses the erf form by about 5e-4: the device must not be it.
    let tanh = |x: f64| 0.5 * x * (1.0 + ((2.0 / std::f64::consts::PI).sqrt() * (x + 0.044715 * x.powi(3))).tanh());
    let tanh_gap = x.iter().zip(&got).map(|(&x, &g)| (g as f64 - tanh(x as f64)).abs()).fold(0.0, f64::max);
    println!("ksr_gelu_is_erf: abs err {erf_err:.3e} vs erf form, {tanh_gap:.3e} from the tanh form");
    assert!(erf_err <= 1e-5, "ksr_gelu_is_erf abs err {erf_err:e}");
    assert!(tanh_gap > 1e-4, "gpu_gelu_erf looks like the tanh form ({tanh_gap:e})");
}

#[test]
fn ksr_gated_residual() {
    needs_device();
    let (rows, dim) = (23, SMALL.dim);
    let residual = values(31, rows * dim, 4.0);
    let update = values(32, rows * dim, 2.0);
    let mods = values(33, 6 * dim, 0.5);
    let xattn = values(34, dim, 0.1);
    let rt = upload(&residual, rows, dim);
    let ut = upload(&update, rows, dim);
    let mt = upload(&mods, 1, 6 * dim);
    for gate in [2 * dim, 5 * dim] {
        let gated = gpu_gated_residual_mod(&rt, &ut, &mt, gate).unwrap();
        let got = download(&gated);
        let want: Vec<f64> = (0..rows * dim)
            .map(|i| residual[i] as f64 + update[i] as f64 * mods[gate + i % dim] as f64)
            .collect();
        let err = rel_err(&got, &want);
        println!("ksr_gated_residual gate {gate}: rel err {err:.3e}");
        assert!(err <= 1e-5, "ksr_gated_residual rel err {err:e}");
        // Then the baked cross-attention bias, a row broadcast.
        let biased = download(&gpu_add_cols_broadcast(&gated, &upload(&xattn, 1, dim)).unwrap());
        let want: Vec<f64> = (0..rows * dim).map(|i| got[i] as f64 + xattn[i % dim] as f64).collect();
        let err = rel_err(&biased, &want);
        println!("ksr_gated_residual xattn bias: rel err {err:.3e}");
        assert!(err <= 1e-5, "xattn bias rel err {err:e}");
    }
}

#[test]
fn ksr_rope_device() {
    needs_device();
    // The real 64x64 grid, two heads.
    let (grid, dim) = (64, SMALL.dim);
    let (tokens, heads) = (grid * grid, dim / KSR_HEAD_DIM);
    let x = values(41, tokens * dim, 2.0);
    let rope = KsrRope::upload(&ksr_rope_tables(grid)).unwrap();
    let got = download(&rope.forward(&upload(&x, tokens, dim), heads).unwrap());
    // The oracle's own tables; pair p of a head is lanes (2p, 2p+1).
    let tables = RefRope::new(grid);
    let pairs = KSR_HEAD_DIM / 2;
    let mut want = vec![0.0f64; x.len()];
    for token in 0..tokens {
        for head in 0..heads {
            for p in 0..pairs {
                let (c, s) = (tables.cos[token * pairs + p] as f64, tables.sin[token * pairs + p] as f64);
                let i = token * dim + head * KSR_HEAD_DIM + 2 * p;
                let (x0, x1) = (x[i] as f64, x[i + 1] as f64);
                want[i] = x0 * c - x1 * s;
                want[i + 1] = x0 * s + x1 * c;
            }
        }
    }
    let err = rel_err(&got, &want);
    println!("ksr_rope_device: rel err {err:.3e}");
    assert!(err <= 1e-5, "ksr_rope_device rel err {err:e}");
}

/// BF16 bytes of BF16-exact values.
fn bf16_bytes(values: &[f32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|&v| {
            assert_eq!(v.to_bits() & 0xffff, 0, "{v} is not a BF16 value");
            ((v.to_bits() >> 16) as u16).to_le_bytes()
        })
        .collect()
}

#[test]
fn ksr_linear_bf16() {
    needs_device();
    let owner = WeightOwner::new("ksr-linear-test");
    // The small model's linears: patch embed, q/k/v/out, FF in, FF out; then a real-width row block.
    for (case, (rows, k, n)) in [(16, KSR_PATCH_VEC, 256), (16, 256, 256), (16, 256, 512), (16, 512, 256), (32, 2560, 256)]
        .into_iter()
        .enumerate()
    {
        let seed = 50 + case as u64 * 4;
        // Activations are not BF16 values: both devices stage them by round-to-nearest-even (Metal's
        // BF16 matrix-matrix kernel too), so `KsrOperands::Bf16` is the oracle on CUDA and Metal.
        let x = values(seed, rows * k, 3.0);
        let w: Vec<f32> = values(seed + 1, n * k, 1.0 / (k as f32).sqrt()).into_iter().map(bf16_rne).collect();
        let bias: Vec<f32> = values(seed + 2, n, 0.1).into_iter().map(bf16_rne).collect();
        let bytes = bf16_bytes(&w);
        let key = format!("linear{case}");
        let linear = KsrLinear { key: &key, bytes: &bytes, out: n, bias: &bias };
        let got = download(&linear.forward(&upload(&x, rows, k), &owner).unwrap());
        let staged: Vec<f64> = x.iter().map(|&v| bf16_rne(v) as f64).collect();
        let mut want = Vec::with_capacity(rows * n);
        for row in staged.chunks_exact(k) {
            for (o, weights) in w.chunks_exact(k).enumerate() {
                want.push(bias[o] as f64 + row.iter().zip(weights).map(|(&a, &b)| a * b as f64).sum::<f64>());
            }
        }
        let err = rel_err(&got, &want);
        println!("ksr_linear_bf16 [{rows}x{k}] -> {n}: rel err {err:.3e}");
        assert!(err <= 1e-4, "ksr_linear_bf16 rel err {err:e}");
    }
}

/// Plain softmax attention per head in f64, token-major `[token][head][128]`.
fn attention_reference(q: &[f32], k: &[f32], v: &[f32], seq: usize, heads: usize) -> Vec<f64> {
    let dim = heads * KSR_HEAD_DIM;
    let scale = 1.0 / (KSR_HEAD_DIM as f64).sqrt();
    let mut out = vec![0.0f64; seq * dim];
    let mut weights = vec![0.0f64; seq];
    for head in 0..heads {
        let lane = |t: usize| t * dim + head * KSR_HEAD_DIM..t * dim + (head + 1) * KSR_HEAD_DIM;
        for i in 0..seq {
            let qi = &q[lane(i)];
            for (j, weight) in weights.iter_mut().enumerate() {
                *weight = qi.iter().zip(&k[lane(j)]).map(|(&a, &b)| a as f64 * b as f64).sum::<f64>() * scale;
            }
            let max = weights.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            weights.iter_mut().for_each(|w| *w = (*w - max).exp());
            let sum: f64 = weights.iter().sum();
            let row = &mut out[lane(i)];
            for (j, &weight) in weights.iter().enumerate() {
                for (o, &vj) in row.iter_mut().zip(&v[lane(j)]) {
                    *o += weight / sum * vj as f64;
                }
            }
        }
    }
    out
}

#[test]
fn ksr_attention_128() {
    needs_device();
    let heads = 2;
    let dim = heads * KSR_HEAD_DIM;
    // The small model's 16 tokens, then several key tiles. q and k have unit RMS per lane, as after the
    // head RMSNorm with unit gains (plan risk 3: the fused kernel stages q, k and v as f16).
    for seq in [16, 256] {
        let unit = 3f32.sqrt();
        let q = values(61 + seq as u64, seq * dim, unit);
        let k = values(62 + seq as u64, seq * dim, unit);
        let v = values(63 + seq as u64, seq * dim, 2.0);
        let scale = 1.0 / (KSR_HEAD_DIM as f32).sqrt();
        let out = gpu_attention_packed(&upload(&q, seq, dim), &upload(&k, seq, dim), &upload(&v, seq, dim), heads, scale)
            .unwrap();
        let got = download(&out);
        let want = attention_reference(&q, &k, &v, seq, heads);
        let cos = cosine(&got, &want);
        let rms = (want.iter().map(|w| w * w).sum::<f64>() / want.len() as f64).sqrt();
        let max_abs = got.iter().zip(&want).map(|(&g, &w)| (g as f64 - w).abs()).fold(0.0, f64::max);
        println!("ksr_attention_128 seq {seq}: cosine {cos:.7}, max abs {max_abs:.3e} = {:.3e} x output RMS", max_abs / rms);
        assert!(cos >= 0.9999, "ksr_attention_128 cosine {cos}");
        assert!(max_abs <= 5e-3 * rms, "ksr_attention_128 max abs {max_abs:e} > 5e-3 x RMS {rms:e}");
    }
}

/// The synthetic model as a transformer file, removed when dropped.
struct SyntheticFile(PathBuf);

impl SyntheticFile {
    fn write(cfg: &KsrConfig, w: &RefWeights<'_>, tag: &str) -> Self {
        enum Dtype {
            Bf16,
            F32,
        }
        let (dim, ff, td) = (cfg.dim, cfg.ff, cfg.time_dim);
        let mut tensors: Vec<(String, Dtype, Vec<usize>, &[f32])> = vec![
            ("visual_embeddings.in_layer.weight".into(), Dtype::Bf16, vec![dim, KSR_PATCH_VEC], w.embed.weight),
            ("visual_embeddings.in_layer.bias".into(), Dtype::Bf16, vec![dim], w.embed.bias.unwrap()),
            ("time_embed_table".into(), Dtype::F32, vec![KSR_STEPS, td], w.time_embed_table),
            ("out_layer.modulation.out_layer.weight".into(), Dtype::F32, vec![2 * dim, td], w.out_modulation.weight),
            ("out_layer.modulation.out_layer.bias".into(), Dtype::F32, vec![2 * dim], w.out_modulation.bias.unwrap()),
            ("out_layer.out_layer.weight".into(), Dtype::Bf16, vec![KSR_PATCH_VEC, dim], w.out_layer.weight),
            ("out_layer.out_layer.bias".into(), Dtype::Bf16, vec![KSR_PATCH_VEC], w.out_layer.bias.unwrap()),
        ];
        for (n, b) in w.blocks.iter().enumerate() {
            let p = format!("visual_transformer_blocks.{n}");
            tensors.push((format!("{p}.visual_modulation_table"), Dtype::Bf16, vec![KSR_STEPS, 6 * dim], b.modulation_table));
            tensors.push((format!("{p}.xattn_bias_table"), Dtype::F32, vec![KSR_STEPS, dim], b.xattn_bias_table));
            for (name, linear) in [("to_query", b.to_query), ("to_key", b.to_key), ("to_value", b.to_value), ("out_layer", b.out_layer)] {
                tensors.push((format!("{p}.self_attention.{name}.weight"), Dtype::Bf16, vec![dim, dim], linear.weight));
                tensors.push((format!("{p}.self_attention.{name}.bias"), Dtype::Bf16, vec![dim], linear.bias.unwrap()));
            }
            tensors.push((format!("{p}.self_attention.query_norm.weight"), Dtype::Bf16, vec![KSR_HEAD_DIM], b.query_norm));
            tensors.push((format!("{p}.self_attention.key_norm.weight"), Dtype::Bf16, vec![KSR_HEAD_DIM], b.key_norm));
            tensors.push((format!("{p}.feed_forward.in_layer.weight"), Dtype::Bf16, vec![ff, dim], b.ff_in));
            tensors.push((format!("{p}.feed_forward.out_layer.weight"), Dtype::Bf16, vec![dim, ff], b.ff_out));
        }
        let mut header = Vec::new();
        let mut payload = Vec::new();
        for (name, dtype, shape, data) in &tensors {
            assert_eq!(shape.iter().product::<usize>(), data.len(), "{name}");
            let start = payload.len();
            let dtype = match dtype {
                Dtype::Bf16 => {
                    payload.extend(bf16_bytes(data));
                    "BF16"
                }
                Dtype::F32 => {
                    payload.extend(data.iter().flat_map(|v| v.to_le_bytes()));
                    "F32"
                }
            };
            let shape: Vec<String> = shape.iter().map(|s| s.to_string()).collect();
            header.push(format!(
                "\"{name}\":{{\"dtype\":\"{dtype}\",\"shape\":[{}],\"data_offsets\":[{start},{}]}}",
                shape.join(","),
                payload.len()
            ));
        }
        let header = format!("{{{}}}", header.join(",")).into_bytes();
        let mut file = (header.len() as u64).to_le_bytes().to_vec();
        file.extend(header);
        file.extend(payload);
        let path = std::env::temp_dir().join(format!("ksr-{tag}-{}.safetensors", std::process::id()));
        std::fs::write(&path, file).unwrap();
        Self(path)
    }
}

impl Drop for SyntheticFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn check_forward(label: &str, got: &[f32], want: &[f32]) {
    let want = wide(want);
    let cos = cosine(got, &want);
    let rel = rel_rms_err(got, &want);
    println!("{label}: cosine {cos:.7}, rel RMS err {rel:.3e}");
    assert!(cos >= 0.999, "{label} cosine {cos}");
    assert!(rel <= 2e-2, "{label} rel RMS err {rel:e}");
}

#[test]
fn ksr_small_forward() {
    needs_device();
    let synthetic = RefSynthetic::new(&oracle_config(&SMALL), 0x5eed_0001);
    let oracle = synthetic.weights();
    let file = SyntheticFile::write(&SMALL, &oracle, "small-forward");
    let weights = KsrWeights::load_config(&file.0, SMALL).unwrap();
    let model = KsrTransformer::prepare(&weights).unwrap();
    let lq = RefSynthetic::latent(&oracle_config(&SMALL), 0x1a7e_0002);
    let default_x4 = KsrTimestep::from_creativity(KsrScale::X4, 4).unwrap();
    for step in [KsrTimestep::from_baked(0.005).unwrap(), default_x4, KsrTimestep::from_baked(0.38).unwrap()] {
        let i = step.index();
        let device_step = ksr_step(&model, &weights, step).unwrap();
        let mut seen = Vec::new();
        let mut hook = |label: &str, fraction: f64| -> makepad_ai_vision::Result<()> {
            seen.push((label.to_string(), fraction));
            Ok(())
        };
        let mut progress: Option<makepad_ai_vision::ProgressHook> = Some(&mut hook);
        let got = ksr_predict(&model, &weights, &device_step, &lq, None, &mut progress).unwrap();
        assert_eq!(seen.len(), SMALL.blocks);
        assert_eq!(seen.last().map(|(_, f)| *f), Some(1.0));
        let want = ref_forward(&oracle_config(&SMALL), &oracle, &lq, i, KsrOperands::Bf16);
        check_forward(&format!("ksr_small_forward step {i} (t {})", step.t()), &got, &want);
    }
}

#[test]
fn ksr_small_blocks() {
    needs_device();
    let synthetic = RefSynthetic::new(&oracle_config(&SMALL), 0x5eed_0003);
    let oracle = synthetic.weights();
    let file = SyntheticFile::write(&SMALL, &oracle, "small-blocks");
    let weights = KsrWeights::load_config(&file.0, SMALL).unwrap();
    let model = KsrTransformer::prepare(&weights).unwrap();
    let step = KsrTimestep::from_creativity(KsrScale::X2, 4).unwrap();
    let device_step = ksr_step(&model, &weights, step).unwrap();
    let (i, dim, tokens) = (step.index(), SMALL.dim, SMALL.tokens());
    let rope = RefRope::new(SMALL.grid);
    let x = values(71, tokens * dim, 1.0);
    for (n, block) in oracle.blocks.iter().enumerate() {
        let got = download(&ksr_block(&model, &weights, &device_step, n, &upload(&x, tokens, dim)).unwrap());
        let mods = &block.modulation_table[i * 6 * dim..(i + 1) * 6 * dim];
        let xattn = &block.xattn_bias_table[i * dim..(i + 1) * dim];
        let want = ref_block(&x, block, mods, xattn, &rope, KsrOperands::Bf16);
        check_forward(&format!("ksr_small_blocks block {n}"), &got, &want);
    }
}

#[test]
fn ksr_predict_cancels_between_blocks() {
    needs_device();
    let synthetic = RefSynthetic::new(&oracle_config(&SMALL), 0x5eed_0005);
    let file = SyntheticFile::write(&SMALL, &synthetic.weights(), "cancel");
    let weights = KsrWeights::load_config(&file.0, SMALL).unwrap();
    let model = KsrTransformer::prepare(&weights).unwrap();
    let step = ksr_step(&model, &weights, KsrTimestep::from_baked(0.05).unwrap()).unwrap();
    let lq = RefSynthetic::latent(&oracle_config(&SMALL), 9);
    let blocks_run = std::cell::Cell::new(0);
    let mut hook = |_: &str, _: f64| -> makepad_ai_vision::Result<()> {
        blocks_run.set(blocks_run.get() + 1);
        Ok(())
    };
    let mut progress: Option<makepad_ai_vision::ProgressHook> = Some(&mut hook);
    // Cancel once the first block has reported.
    let cancel: &dyn Fn() -> bool = &|| blocks_run.get() >= 1;
    let result = ksr_predict(&model, &weights, &step, &lq, Some(cancel), &mut progress);
    assert!(matches!(result, Err(DiffusionError::Cancelled)), "{:?}", result.err());
    assert_eq!(blocks_run.get(), 1);
    // A transformer refuses another file's weights.
    let other_file = SyntheticFile::write(&SMALL, &synthetic.weights(), "cancel-other");
    let other = KsrWeights::load_config(&other_file.0, SMALL).unwrap();
    assert!(ksr_step(&model, &other, KsrTimestep::from_baked(0.05).unwrap()).is_err());
    // The header contract holds: the small file is not the real model.
    assert!(KsrWeights::load(&file.0).is_err());
}
