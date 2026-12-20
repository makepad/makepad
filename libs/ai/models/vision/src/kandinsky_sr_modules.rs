// Ported from Hugging Face diffusers v0.41.0,
// `src/diffusers/models/transformers/transformer_kandinsky.py`.
// Copyright 2025 The Kandinsky Team and The HuggingFace Team. All rights reserved.
// SPDX-License-Identifier: Apache-2.0
// Changes: Rust port of Kandinsky5VisualEmbeddings, RoPE3D, Attention, FeedForward, Modulation and
// OutLayer onto the Makepad GPU stack; regular attention only.

//! The Kandinsky 5 visual modules Kandinsky ImageSR 2.0 runs. Host parts: the patch embedding's and the
//! out layer's token orders, the 3D RoPE tables and the out layer's modulation table. Device parts, on
//! `makepad_ai_common::gpu` (one import path for CUDA and Metal): the BF16 linear, the patch embedding,
//! the attention, the feed-forward and the out layer, with activations f32 between ops (plan R6).

use crate::kandinsky_sr::{
    KSR_AXES, KSR_HEAD_DIM, KSR_LATENT_CHANNELS, KSR_LN_EPS, KSR_PATCH, KSR_PATCH_VEC, KSR_RMS_EPS, KSR_ROPE_THETA,
};
use crate::{DiffusionError, Result};
use makepad_ai_common::gpu::{
    gpu_attention_packed, gpu_gelu_erf, gpu_layer_norm_mod, gpu_linear_nt_cached_bf16_f32acc, gpu_rms_norm_mul,
    gpu_rope_interleaved, gpu_upload, GpuLinearPart, GpuTensor,
};
use makepad_ai_common::quant::GGML_TYPE_BF16;
use makepad_ai_loader::WeightOwner;

fn check_len(what: &str, got: usize, expected: usize) -> Result<()> {
    if got != expected {
        return Err(DiffusionError::model(format!(
            "kandinsky sr {what} has {got} values, expected {expected}"
        )));
    }
    Ok(())
}

/// `Kandinsky5VisualEmbeddings`' patch order, from a planar latent `[16][2*grid][2*grid]` to tokens
/// `[grid*grid][64]`: token `gy*grid + gx`, element `(py*2 + px)*16 + c` = `lq[c][2*gy+py][2*gx+px]`
/// (patch-major, channel-minor).
pub fn ksr_patchify(lq: &[f32], grid: usize) -> Result<Vec<f32>> {
    let side = grid * KSR_PATCH;
    check_len("latent", lq.len(), KSR_LATENT_CHANNELS * side * side)?;
    let mut tokens = vec![0.0f32; grid * grid * KSR_PATCH_VEC];
    for (token, vector) in tokens.chunks_exact_mut(KSR_PATCH_VEC).enumerate() {
        let (gy, gx) = (token / grid, token % grid);
        for py in 0..KSR_PATCH {
            for px in 0..KSR_PATCH {
                let y = gy * KSR_PATCH + py;
                let x = gx * KSR_PATCH + px;
                for c in 0..KSR_LATENT_CHANNELS {
                    vector[(py * KSR_PATCH + px) * KSR_LATENT_CHANNELS + c] = lq[(c * side + y) * side + x];
                }
            }
        }
    }
    Ok(tokens)
}

/// `Kandinsky5OutLayer`'s unpatch order, from tokens `[grid*grid][64]` to a planar latent: element
/// `c*4 + py*2 + px` of token `gy*grid + gx` goes to `pred[c][2*gy+py][2*gx+px]` (channel-major,
/// patch-minor: not the patchify order).
pub fn ksr_unpatchify(tokens: &[f32], grid: usize) -> Result<Vec<f32>> {
    let side = grid * KSR_PATCH;
    check_len("prediction", tokens.len(), grid * grid * KSR_PATCH_VEC)?;
    let mut pred = vec![0.0f32; KSR_LATENT_CHANNELS * side * side];
    for (token, vector) in tokens.chunks_exact(KSR_PATCH_VEC).enumerate() {
        let (gy, gx) = (token / grid, token % grid);
        for c in 0..KSR_LATENT_CHANNELS {
            for py in 0..KSR_PATCH {
                for px in 0..KSR_PATCH {
                    let y = gy * KSR_PATCH + py;
                    let x = gx * KSR_PATCH + px;
                    pred[(c * side + y) * side + x] = vector[(c * KSR_PATCH + py) * KSR_PATCH + px];
                }
            }
        }
    }
    Ok(pred)
}

/// `Kandinsky5RoPE3D` for one frame of `grid x grid` tokens: `cos` and `sin`, `[grid*grid][64]`, one
/// column per rotated lane pair of a head.
#[derive(Clone, Debug)]
pub struct KsrRopeTables {
    pub cos: Vec<f32>,
    pub sin: Vec<f32>,
}

impl KsrRopeTables {
    pub const PAIRS: usize = KSR_HEAD_DIM / 2;
}

/// Pair order inside a head: the time axis' 16 pairs at position 0, then 24 height pairs at `gy`, then
/// 24 width pairs at `gx`; an axis of `d` lanes turns pair `j` by `pos * 10000^(-j / (d/2))`, and
/// `scale_factor` is (1, 1, 1). Built in f64, stored as f32.
pub fn ksr_rope_tables(grid: usize) -> KsrRopeTables {
    let pairs = KsrRopeTables::PAIRS;
    let mut frequencies = Vec::with_capacity(pairs);
    for (axis, &lanes) in KSR_AXES.iter().enumerate() {
        let half = lanes / 2;
        for j in 0..half {
            frequencies.push((axis, (-KSR_ROPE_THETA.ln() * j as f64 / half as f64).exp()));
        }
    }
    let tokens = grid * grid;
    let mut tables = KsrRopeTables { cos: vec![0.0; tokens * pairs], sin: vec![0.0; tokens * pairs] };
    for token in 0..tokens {
        let position = [0.0, (token / grid) as f64, (token % grid) as f64];
        for (pair, &(axis, frequency)) in frequencies.iter().enumerate() {
            let angle = position[axis] * frequency;
            tables.cos[token * pairs + pair] = angle.cos() as f32;
            tables.sin[token * pairs + pair] = angle.sin() as f32;
        }
    }
    tables
}

/// The out layer's `Kandinsky5Modulation` for every baked timestep:
/// `table[i] = W * silu(time_embed[i]) + b`, with `time_embed` `[steps][time_dim]`, `W`
/// `[2*dim][time_dim]` and `b` `[2*dim]` (all F32 in the file); row `i` is `shift` then `scale`.
/// Evaluated once at load in f64, stored as f32.
pub fn ksr_out_modulation_table(time_embed: &[f32], weight: &[f32], bias: &[f32]) -> Result<Vec<f32>> {
    let outputs = bias.len();
    if outputs == 0 || weight.len() % outputs != 0 {
        return Err(DiffusionError::model(format!(
            "kandinsky sr out modulation weight of {} values does not fit {outputs} outputs",
            weight.len()
        )));
    }
    let time_dim = weight.len() / outputs;
    if time_dim == 0 || time_embed.len() % time_dim != 0 {
        return Err(DiffusionError::model(format!(
            "kandinsky sr time embedding of {} values does not fit rows of {time_dim}",
            time_embed.len()
        )));
    }
    let mut table = Vec::with_capacity(time_embed.len() / time_dim * outputs);
    for row in time_embed.chunks_exact(time_dim) {
        let activated: Vec<f64> = row.iter().map(|&x| x as f64 / (1.0 + (-x as f64).exp())).collect();
        for (w, &b) in weight.chunks_exact(time_dim).zip(bias) {
            let sum: f64 = w.iter().zip(&activated).map(|(&w, &a)| w as f64 * a).sum();
            table.push((sum + b as f64) as f32);
        }
    }
    Ok(table)
}

/// One `nn.Linear` of the transformer file: its BF16 `[out][in]` row-major bytes as mapped, cached on
/// the device under `key` (the tensor's name) on first use; `bias` is f32, empty for none.
#[derive(Clone, Copy, Debug)]
pub struct KsrLinear<'a> {
    pub key: &'a str,
    pub bytes: &'a [u8],
    pub out: usize,
    pub bias: &'a [f32],
}

impl KsrLinear<'_> {
    /// `x [rows][in]` to `[rows][out]`: BF16 operands, f32 accumulation and output.
    pub fn forward(&self, x: &GpuTensor, owner: &WeightOwner) -> Result<GpuTensor> {
        let part = GpuLinearPart { bt_ggml_type: GGML_TYPE_BF16, n: self.out, cache_key: self.key, bytes: self.bytes };
        gpu_linear_nt_cached_bf16_f32acc(x, owner, &[part], self.bias).map_err(DiffusionError::model)
    }
}

/// A per-head `nn.RMSNorm` over [`KSR_HEAD_DIM`] lanes: `y = x * rsqrt(mean(x^2) + eps) * gain`, with
/// `eps` = [`KSR_RMS_EPS`]; `gain` is cached on the device under `key`.
#[derive(Clone, Copy, Debug)]
pub struct KsrHeadNorm<'a> {
    pub key: &'a str,
    pub gain: &'a [f32],
}

impl KsrHeadNorm<'_> {
    pub fn forward(&self, x: &GpuTensor, owner: &WeightOwner) -> Result<GpuTensor> {
        gpu_rms_norm_mul(x, KSR_HEAD_DIM, owner, self.key, self.gain, KSR_RMS_EPS).map_err(DiffusionError::model)
    }
}

/// [`ksr_rope_tables`] on the device: `cos` and `sin`, `[tokens][64]`.
pub struct KsrRope {
    pub cos: GpuTensor,
    pub sin: GpuTensor,
}

impl KsrRope {
    pub fn upload(tables: &KsrRopeTables) -> Result<Self> {
        let tokens = tables.cos.len() / KsrRopeTables::PAIRS;
        Ok(Self {
            cos: gpu_upload(&tables.cos, tokens, KsrRopeTables::PAIRS).map_err(DiffusionError::model)?,
            sin: gpu_upload(&tables.sin, tokens, KsrRopeTables::PAIRS).map_err(DiffusionError::model)?,
        })
    }

    /// Turns lane pairs `(2p, 2p+1)` of every head by pair `p`'s angle: `(x0*c - x1*s, x0*s + x1*c)`.
    pub fn forward(&self, x: &GpuTensor, heads: usize) -> Result<GpuTensor> {
        gpu_rope_interleaved(x, heads, &self.cos, &self.sin).map_err(DiffusionError::model)
    }
}

/// `Kandinsky5VisualEmbeddings`: the planar latent `[16][2*grid][2*grid]` in [`ksr_patchify`]'s order,
/// through `in_layer`, to `x [grid*grid][dim]`.
pub fn ksr_embed(lq: &[f32], grid: usize, in_layer: &KsrLinear<'_>, owner: &WeightOwner) -> Result<GpuTensor> {
    let tokens = ksr_patchify(lq, grid)?;
    let tokens = gpu_upload(&tokens, grid * grid, KSR_PATCH_VEC).map_err(DiffusionError::model)?;
    in_layer.forward(&tokens, owner)
}

/// The weights of one `Kandinsky5Attention`.
#[derive(Clone, Copy, Debug)]
pub struct KsrAttention<'a> {
    pub to_query: KsrLinear<'a>,
    pub to_key: KsrLinear<'a>,
    pub to_value: KsrLinear<'a>,
    pub query_norm: KsrHeadNorm<'a>,
    pub key_norm: KsrHeadNorm<'a>,
    pub out_layer: KsrLinear<'a>,
}

/// `Kandinsky5Attention`, regular attention over all tokens: `q` and `k` RMS-normalised per head with
/// their gains, then turned by the 3D RoPE; `sdpa` at scale `1/sqrt(128)` over `dim / 128` heads, packed
/// token-major `[token][head][128]`; then `out_layer`.
pub fn ksr_attention(h: &GpuTensor, attention: &KsrAttention<'_>, rope: &KsrRope, owner: &WeightOwner) -> Result<GpuTensor> {
    let heads = h.cols() / KSR_HEAD_DIM;
    let rotated = |projection: &KsrLinear<'_>, norm: &KsrHeadNorm<'_>| -> Result<GpuTensor> {
        let projected = projection.forward(h, owner)?;
        let normed = norm.forward(&projected, owner)?;
        drop(projected);
        rope.forward(&normed, heads)
    };
    let q = rotated(&attention.to_query, &attention.query_norm)?;
    let k = rotated(&attention.to_key, &attention.key_norm)?;
    let v = attention.to_value.forward(h, owner)?;
    let scale = 1.0 / (KSR_HEAD_DIM as f32).sqrt();
    let a = gpu_attention_packed(&q, &k, &v, heads, scale).map_err(DiffusionError::model)?;
    drop((q, k, v));
    attention.out_layer.forward(&a, owner)
}

/// `Kandinsky5FeedForward`: `out_layer(gelu(in_layer(h)))`, both linears without bias, GELU the exact
/// erf form (`nn.GELU()`).
pub fn ksr_feed_forward(h: &GpuTensor, in_layer: &KsrLinear<'_>, out_layer: &KsrLinear<'_>, owner: &WeightOwner) -> Result<GpuTensor> {
    let hidden = in_layer.forward(h, owner)?;
    let activated = gpu_gelu_erf(&hidden).map_err(DiffusionError::model)?;
    drop(hidden);
    out_layer.forward(&activated, owner)
}

/// `Kandinsky5OutLayer` before the unpatch: `out_layer(LN(x) * (scale + 1) + shift)`, with `modulation`
/// the step's `[1][2*dim]` row of [`ksr_out_modulation_table`] (shift, then scale); `[tokens][64]`.
pub fn ksr_out_layer(x: &GpuTensor, modulation: &GpuTensor, out_layer: &KsrLinear<'_>, owner: &WeightOwner) -> Result<GpuTensor> {
    let dim = x.cols();
    let h = gpu_layer_norm_mod(x, modulation, dim, 0, KSR_LN_EPS).map_err(DiffusionError::model)?;
    out_layer.forward(&h, owner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kandinsky_sr::{KSR_GRID, KSR_LATENT};

    /// A value that names its own `(c, y, x)`, exact in f32.
    fn code(c: usize, y: usize, x: usize) -> f32 {
        (c * 65536 + y * 256 + x) as f32
    }

    #[test]
    fn ksr_patch_orders() {
        let side = KSR_LATENT;
        let lq: Vec<f32> = (0..KSR_LATENT_CHANNELS * side * side)
            .map(|i| code(i / (side * side), i / side % side, i % side))
            .collect();
        let tokens = ksr_patchify(&lq, KSR_GRID).unwrap();
        // The out layer's order: a token vector built channel-major unpatches to the latent exactly.
        let mut channel_major = vec![0.0f32; tokens.len()];
        for token in 0..KSR_GRID * KSR_GRID {
            let (gy, gx) = (token / KSR_GRID, token % KSR_GRID);
            for c in 0..16 {
                for py in 0..2 {
                    for px in 0..2 {
                        let y = 2 * gy + py;
                        let x = 2 * gx + px;
                        assert_eq!(tokens[token * 64 + (py * 2 + px) * 16 + c], code(c, y, x));
                        channel_major[token * 64 + c * 4 + py * 2 + px] = code(c, y, x);
                    }
                }
            }
        }
        assert_eq!(ksr_unpatchify(&channel_major, KSR_GRID).unwrap(), lq);
        // The two orders differ: patchify's own vectors do not unpatch to the latent.
        assert_ne!(ksr_unpatchify(&tokens, KSR_GRID).unwrap(), lq);
        assert!(ksr_patchify(&lq[1..], KSR_GRID).is_err());
        assert!(ksr_unpatchify(&tokens[1..], KSR_GRID).is_err());
    }

    #[test]
    fn ksr_rope_tables() {
        let tables = super::ksr_rope_tables(KSR_GRID);
        let pairs = KsrRopeTables::PAIRS;
        assert_eq!(pairs, 64);
        assert_eq!(tables.cos.len(), KSR_GRID * KSR_GRID * pairs);
        assert_eq!([KSR_AXES[0] / 2, KSR_AXES[1] / 2, KSR_AXES[2] / 2], [16, 24, 24]);
        let at = |gy: usize, gx: usize, pair: usize| {
            let i = (gy * KSR_GRID + gx) * pairs + pair;
            (tables.cos[i], tables.sin[i])
        };
        let check = |gy: usize, gx: usize, pair: usize, angle: f64| {
            let (cos, sin) = at(gy, gx, pair);
            assert!((cos as f64 - angle.cos()).abs() <= 1e-6, "pair {pair} at ({gx}, {gy})");
            assert!((sin as f64 - angle.sin()).abs() <= 1e-6, "pair {pair} at ({gx}, {gy})");
        };
        for (gy, gx) in [(0, 0), (3, 5), (63, 17), (40, 63)] {
            // The 16 time pairs sit at position 0: identity.
            for pair in 0..16 {
                assert_eq!(at(gy, gx, pair), (1.0, 0.0));
            }
            // Height pairs turn with gy alone, width pairs with gx alone.
            for j in 0..24 {
                let frequency = 10000f64.powf(-(j as f64) / 24.0);
                check(gy, gx, 16 + j, gy as f64 * frequency);
                check(gy, gx, 40 + j, gx as f64 * frequency);
            }
        }
        check(3, 0, 16, 3.0);
        check(0, 5, 40, 5.0);
        check(63, 63, 16 + 23, 63.0 * 10000f64.powf(-23.0 / 24.0));
    }

    #[test]
    fn ksr_out_modulation_rows() {
        // Two steps, time_dim 3, 4 outputs.
        let time_embed = [0.5f32, -1.0, 2.0, 0.0, 1.0, -3.0];
        let weight: Vec<f32> = (0..12).map(|i| i as f32 * 0.25 - 1.0).collect();
        let bias = [0.1f32, -0.2, 0.3, -0.4];
        let table = ksr_out_modulation_table(&time_embed, &weight, &bias).unwrap();
        assert_eq!(table.len(), 8);
        let silu = |x: f64| x / (1.0 + (-x).exp());
        for step in 0..2 {
            for out in 0..4 {
                let mut expected = bias[out] as f64;
                for k in 0..3 {
                    expected += weight[out * 3 + k] as f64 * silu(time_embed[step * 3 + k] as f64);
                }
                assert!((table[step * 4 + out] as f64 - expected).abs() <= 1e-6);
            }
        }
        assert!(ksr_out_modulation_table(&time_embed[1..], &weight, &bias).is_err());
        assert!(ksr_out_modulation_table(&time_embed, &weight[1..], &bias).is_err());
    }
}
