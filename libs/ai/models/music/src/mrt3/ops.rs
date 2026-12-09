//! Depthformer numerics: keyed GEMM dispatch with a deterministic CPU reference, RMSNorm,
//! fp32 LayerNorm, tanh-GELU, half-split RoPE with f64 phase, sliding-window ring attention
//! with sink scalars and DAD, logit soft-cap, Mirror guidance and the Gumbel-max top-k sampler.

use super::weights::{Mrt3LinearData, Mrt3LinearWeight};
use super::{Mrt3ExecMode, Mrt3MirrorConfig};
use crate::backend::WeightOwner;
use crate::{DiffusionError, Result};
use makepad_ai_loader::quant::{GGML_TYPE_BF16, GGML_TYPE_Q8_0};
use std::borrow::Cow;

/// Eight-lane dot product with a fixed reduction order (deterministic on every host).
#[inline]
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    let n8 = a.len() / 8 * 8;
    let mut acc = [0.0f32; 8];
    for (ca, cb) in a[..n8].chunks_exact(8).zip(b[..n8].chunks_exact(8)) {
        for l in 0..8 {
            acc[l] += ca[l] * cb[l];
        }
    }
    let mut s = ((acc[0] + acc[4]) + (acc[1] + acc[5])) + ((acc[2] + acc[6]) + (acc[3] + acc[7]));
    for i in n8..a.len() {
        s += a[i] * b[i];
    }
    s
}

/// `out[m, n] = a[m, k] · W[n, k]^T + bias[n]` for an `[n = rows, k = cols]` weight.
///
/// `Auto` tries the keyed Metal/CUDA GEMM first: BF16 and Q8_0 bytes go through
/// `try_matmul_nt_ggml_bytes_cached` (a device error propagates, `None` falls back to the CPU),
/// F32 weights through `metal_accel::linear_nt_w` (which keeps its own small-GEMM floor).
/// `CpuOnly` always runs the deterministic CPU reference.
pub fn linear_nt(a: &[f32], m: usize, w: &Mrt3LinearWeight, owner: &WeightOwner, exec: Mrt3ExecMode) -> Result<Vec<f32>> {
    let (k, n) = (w.cols, w.rows);
    if a.len() != m * k {
        return Err(DiffusionError::model(format!(
            "mrt3 linear {}: input {} floats, expected {m} x {k}",
            w.cache_key,
            a.len()
        )));
    }
    #[cfg(test)]
    if exec == Mrt3ExecMode::CpuBf16Inputs && matches!(w.data, Mrt3LinearData::Bf16(_)) {
        let rounded: Vec<_> = a.iter().copied().map(bf16_rn).collect();
        return Ok(linear_nt_cpu(&rounded, m, w));
    }
    if exec == Mrt3ExecMode::Auto {
        let gpu = match &w.data {
            Mrt3LinearData::F32(fw) => crate::metal_accel::linear_nt_w(a, fw, w.bias.as_deref(), m, k, n),
            Mrt3LinearData::Bf16(bytes) | Mrt3LinearData::Q8_0(bytes) => {
                let ty = if matches!(w.data, Mrt3LinearData::Bf16(_)) { GGML_TYPE_BF16 } else { GGML_TYPE_Q8_0 };
                match makepad_ai_common::accel::try_matmul_nt_ggml_bytes_cached(a, ty, m, k, n, owner, &w.cache_key, || {
                    Ok(Cow::Borrowed(bytes.as_slice()))
                }) {
                    Some(Ok(mut out)) => {
                        add_bias(&mut out, w.bias.as_deref(), n);
                        Some(out)
                    }
                    Some(Err(err)) => return Err(DiffusionError::model(err)),
                    None => None,
                }
            }
        };
        if let Some(out) = gpu {
            if out.len() != m * n {
                return Err(DiffusionError::model(format!(
                    "mrt3 linear {}: device returned {} floats, expected {}",
                    w.cache_key,
                    out.len(),
                    m * n
                )));
            }
            return Ok(out);
        }
    }
    Ok(linear_nt_cpu(a, m, w))
}

#[cfg(test)]
fn bf16_rn(v: f32) -> f32 {
    let bits = v.to_bits();
    if v.is_nan() {
        return f32::from_bits((bits & 0xffff_0000) | 0x0040_0000);
    }
    let tie_bit = (bits >> 16) & 1;
    f32::from_bits(bits.wrapping_add(0x7fff + tie_bit) & 0xffff_0000)
}

fn add_bias(out: &mut [f32], bias: Option<&[f32]>, n: usize) {
    if let Some(b) = bias {
        for row in out.chunks_mut(n) {
            for (v, bv) in row.iter_mut().zip(b) {
                *v += *bv;
            }
        }
    }
}

/// Pure-Rust reference: dequantize each weight row to f32 and dot it with every input row.
pub fn linear_nt_cpu(a: &[f32], m: usize, w: &Mrt3LinearWeight) -> Vec<f32> {
    let (k, n) = (w.cols, w.rows);
    let mut out = vec![0.0f32; m * n];
    let mut row = vec![0.0f32; k];
    for j in 0..n {
        let wrow: &[f32] = match &w.data {
            Mrt3LinearData::F32(fw) => &fw.as_slice()[j * k..(j + 1) * k],
            _ => {
                w.dequant_row(j, &mut row);
                &row
            }
        };
        let b = w.bias.as_ref().map_or(0.0, |b| b[j]);
        for i in 0..m {
            out[i * n + j] = dot(&a[i * k..(i + 1) * k], wrow) + b;
        }
    }
    out
}

/// `x * rsqrt(mean(x^2) + eps) * g`, in place.
pub fn rms_norm(x: &mut [f32], g: &[f32], eps: f32) {
    let ms = dot(x, x) / x.len() as f32;
    let r = 1.0 / (ms + eps).sqrt();
    for (v, gv) in x.iter_mut().zip(g) {
        *v = *v * r * gv;
    }
}

/// `Fp32LayerNormalization`: `(x - mean) * rsqrt(var + eps) * scale + bias`, in place.
pub fn fp32_layer_norm(x: &mut [f32], scale: &[f32], bias: &[f32], eps: f32) {
    let n = x.len() as f32;
    let mean = x.iter().sum::<f32>() / n;
    let var = x.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / n;
    let r = 1.0 / (var + eps).sqrt();
    for ((v, s), b) in x.iter_mut().zip(scale).zip(bias) {
        *v = (*v - mean) * r * s + b;
    }
}

/// `0.5 z (1 + tanh(0.7978845608 (z + 0.044715 z^3)))`.
#[inline]
pub fn gelu_approx(z: f32) -> f32 {
    0.5 * z * (1.0 + (0.797_884_6 * (z + 0.044_715 * z * z * z)).tanh())
}

/// Half-split RoPE over `num_heads` heads of `d_head`: pairs `(j, j + d_head/2)` rotate by
/// `pos * theta^(-2j / d_head)`, the phase computed in f64 so large frame indices stay exact.
pub fn rope_half_split(x: &mut [f32], num_heads: usize, d_head: usize, pos: usize, theta: f32) {
    let half = d_head / 2;
    for j in 0..half {
        let inv = (theta as f64).powf(-2.0 * j as f64 / d_head as f64);
        let (s, c) = (pos as f64 * inv).sin_cos();
        let (s, c) = (s as f32, c as f32);
        for h in 0..num_heads {
            let base = h * d_head;
            let (x1, x2) = (x[base + j], x[base + j + half]);
            x[base + j] = x1 * c - x2 * s;
            x[base + j + half] = x2 * c + x1 * s;
        }
    }
}

/// Distance-aware decay (`transformer.py:165-173`, `eval_weighting=True, eval_renormalize=False`):
/// `keep_prob(d) = 1 - max(rate - alpha^d, 0)` for absolute frame distance `d`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DadParams {
    pub alpha: f32,
    pub rate: f32,
}

pub fn dad_keep_prob(d: usize, alpha: f32, rate: f32) -> f32 {
    1.0 - (rate - alpha.powi(d as i32)).max(0.0)
}

/// One batch row of a KV ring: `[capacity, num_heads, d_head]` keys and values; position `p`
/// lives in slot `p % capacity`.
#[derive(Clone, Copy)]
pub struct RingView<'a> {
    pub k: &'a [f32],
    pub v: &'a [f32],
    pub capacity: usize,
    pub num_heads: usize,
    pub d_head: usize,
}

/// Causal attention of one query over positions `start..=t` of a ring. Per-head `sink` logits
/// join the softmax denominator with a zero value vector; `dad` then scales each past
/// position's probability by `keep_prob(t - p)` without renormalizing.
pub fn ring_attention(q: &[f32], ring: RingView<'_>, t: usize, start: usize, sink: Option<&[f32]>, dad: Option<DadParams>, out: &mut [f32]) {
    let (h_n, d) = (ring.num_heads, ring.d_head);
    let stride = h_n * d;
    let scale = 1.0 / (d as f32).sqrt();
    let mut scores = Vec::with_capacity(t + 1 - start);
    for h in 0..h_n {
        let qh = &q[h * d..(h + 1) * d];
        scores.clear();
        let mut max = sink.map_or(f32::NEG_INFINITY, |s| s[h]);
        for p in start..=t {
            let slot = p % ring.capacity;
            let s = dot(qh, &ring.k[slot * stride + h * d..][..d]) * scale;
            max = max.max(s);
            scores.push(s);
        }
        let mut denom = sink.map_or(0.0, |s| (s[h] - max).exp());
        for s in scores.iter_mut() {
            *s = (*s - max).exp();
            denom += *s;
        }
        let oh = &mut out[h * d..(h + 1) * d];
        oh.fill(0.0);
        for (i, p) in (start..=t).enumerate() {
            let mut prob = scores[i] / denom;
            if let Some(dad) = dad {
                prob *= dad_keep_prob(t - p, dad.alpha, dad.rate);
            }
            let vh = &ring.v[(p % ring.capacity) * stride + h * d..][..d];
            for (o, v) in oh.iter_mut().zip(vh) {
                *o += prob * v;
            }
        }
    }
}

/// `cap * tanh(x / cap)`, in place.
pub fn soft_cap_inplace(x: &mut [f32], cap: f32) {
    for v in x.iter_mut() {
        *v = cap * (*v / cap).tanh();
    }
}

pub fn log_softmax_inplace(x: &mut [f32]) {
    let max = x.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let lse = max + x.iter().map(|v| (v - max).exp()).sum::<f32>().ln();
    for v in x.iter_mut() {
        *v -= lse;
    }
}

/// Mirror weight of RVQ level `q`: coarse style below `cutoff`, fine style above, linear across
/// the fractional level that straddles it.
pub fn mirror_weight(mirror: &Mrt3MirrorConfig, q: usize) -> f32 {
    let gate = (mirror.cutoff - q as f32).clamp(0.0, 1.0);
    gate * mirror.coarse_style.clamp(-1.5, 1.5) + (1.0 - gate) * mirror.fine_style.clamp(-1.5, 1.5)
}

/// `(1 - w) * lp_prompt + w * lp_live_ref`.
pub fn mirror_guidance(lp_prompt: &[f32], lp_live_ref: &[f32], w: f32) -> Vec<f32> {
    lp_prompt.iter().zip(lp_live_ref).map(|(a, b)| (1.0 - w) * a + w * b).collect()
}

/// SplitMix64 step.
pub fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// 53 random bits -> `u` strictly inside `(0, 1)` as f32.
pub fn unit_open_from_bits(r: u64) -> f32 {
    ((((r >> 11) as f64 + 0.5) * (1.0 / (1u64 << 53) as f64)).clamp(1e-7, 1.0 - 1e-7)) as f32
}

/// Lowest index of the largest value.
pub fn argmax(x: &[f32]) -> usize {
    let mut best = 0;
    for (i, v) in x.iter().enumerate() {
        if *v > x[best] {
            best = i;
        }
    }
    best
}

/// Top-k sampling by Gumbel-max. `temperature <= 1e-6` is greedy argmax (no RNG draw);
/// `top_k == 0 || top_k >= len` keeps the full vocabulary, else the `top_k` largest logits
/// (lowest index on ties). One uniform is drawn per vocabulary entry in index order, so the
/// RNG stream does not depend on `top_k`.
pub fn sample_token(logits: &[f32], temperature: f32, top_k: usize, rng: &mut u64) -> usize {
    if !(temperature > 1e-6) {
        return argmax(logits);
    }
    let n = logits.len();
    let mut keep = vec![true; n];
    if top_k > 0 && top_k < n {
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by(|&a, &b| logits[b].total_cmp(&logits[a]).then(a.cmp(&b)));
        keep.fill(false);
        for &i in &order[..top_k] {
            keep[i] = true;
        }
    }
    let mut best = (f32::NEG_INFINITY, None);
    for i in 0..n {
        let u = unit_open_from_bits(splitmix64(rng));
        if !keep[i] {
            continue;
        }
        let g = logits[i] / temperature - (-u.ln()).ln();
        if g > best.0 {
            best = (g, Some(i));
        }
    }
    best.1.unwrap_or_else(|| argmax(logits))
}
