// Ported from Kandinsky ImageSR 2.0, kandinskylab/Kandinsky-ImageSR-2.0-Demo @ f8635f60
// (`baked_transformer.py`, `pipeline.py`, `tiling.py`). MIT License, Copyright (c) 2026 gen-ai-team.

//! A plain f32 CPU oracle of the Kandinsky ImageSR 2.0 transformer forward (plan 2.2), transcribed from
//! the reference Python on its own: `KandinskyImageSRBakedBlock.forward`, the diffusers
//! `Kandinsky5Attention` processor, `Kandinsky5FeedForward`, `Kandinsky5OutLayer`, `Kandinsky5RoPE3D`
//! and the patch embedding's `view`/`permute`. It shares no code with the device path or the host tables
//! so that agreement between the two is evidence, not an echo. Norm statistics, softmax and the
//! attention sums run in f64; GEMM dot products in f32 with eight fixed partial sums.
//!
//! [`RefConfig`] carries the sizes, so the same oracle runs a small synthetic model in CI and single
//! real-size blocks in the validator. The reference's own per-op BF16 rounding under autocast is not
//! reproduced (plan R6); [`KsrOperands::Bf16`] rounds only GEMM operands, as the CUDA linear stages them.

use crate::kandinsky_sr::{
    KSR_AXES, KSR_BLOCKS, KSR_DIM, KSR_FF, KSR_GRID, KSR_HEAD_DIM, KSR_HEADS, KSR_LATENT_CHANNELS, KSR_LN_EPS,
    KSR_PATCH, KSR_PATCH_VEC, KSR_RMS_EPS, KSR_STEPS, KSR_TIME_DIM,
};
use std::borrow::Cow;

/// How GEMM operands are staged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KsrOperands {
    F32,
    /// Activations and weights rounded to BF16 (round to nearest even) before the f32 product.
    Bf16,
}

/// Model sizes. Heads are always [`KSR_HEAD_DIM`] wide, so RoPE keeps its 16/24/24 pairs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefConfig {
    pub dim: usize,
    pub ff: usize,
    pub blocks: usize,
    pub heads: usize,
    /// Tokens per side; the latent side is `2 * grid`.
    pub grid: usize,
    pub time_dim: usize,
}

impl RefConfig {
    pub const REAL: Self = Self {
        dim: KSR_DIM,
        ff: KSR_FF,
        blocks: KSR_BLOCKS,
        heads: KSR_HEADS,
        grid: KSR_GRID,
        time_dim: KSR_TIME_DIM,
    };
    /// The CI model: dim 256 as 2 heads of 128, ff 512, 2 blocks, a 4x4 token grid.
    pub const SMALL: Self = Self { dim: 256, ff: 512, blocks: 2, heads: 2, grid: 4, time_dim: 32 };

    pub fn tokens(&self) -> usize {
        self.grid * self.grid
    }

    pub fn latent_len(&self) -> usize {
        let side = self.grid * KSR_PATCH;
        KSR_LATENT_CHANNELS * side * side
    }
}

/// `nn.Linear`: `weight` `[out][in]` row-major as stored, optional `bias` `[out]`.
#[derive(Clone, Copy, Debug)]
pub struct RefLinear<'a> {
    pub weight: &'a [f32],
    pub bias: Option<&'a [f32]>,
}

/// One `KandinskyImageSRBakedBlock`.
#[derive(Clone, Copy, Debug)]
pub struct RefBlock<'a> {
    /// `visual_modulation_table`, `[steps][6*dim]`.
    pub modulation_table: &'a [f32],
    /// `xattn_bias_table`, `[steps][dim]`.
    pub xattn_bias_table: &'a [f32],
    pub to_query: RefLinear<'a>,
    pub to_key: RefLinear<'a>,
    pub to_value: RefLinear<'a>,
    pub query_norm: &'a [f32],
    pub key_norm: &'a [f32],
    pub out_layer: RefLinear<'a>,
    /// `feed_forward.in_layer.weight`, `[ff][dim]`, no bias.
    pub ff_in: &'a [f32],
    /// `feed_forward.out_layer.weight`, `[dim][ff]`, no bias.
    pub ff_out: &'a [f32],
}

#[derive(Clone, Debug)]
pub struct RefWeights<'a> {
    /// `visual_embeddings.in_layer`, `[dim][64]`.
    pub embed: RefLinear<'a>,
    pub blocks: Vec<RefBlock<'a>>,
    /// `time_embed_table`, `[steps][time_dim]`.
    pub time_embed_table: &'a [f32],
    /// `out_layer.modulation.out_layer`, `[2*dim][time_dim]`.
    pub out_modulation: RefLinear<'a>,
    /// `out_layer.out_layer`, `[64][dim]`.
    pub out_layer: RefLinear<'a>,
}

/// The RoPE `cos`/`sin` per token and lane pair, `[tokens][64]`.
#[derive(Clone, Debug)]
pub struct RefRope {
    pub cos: Vec<f32>,
    pub sin: Vec<f32>,
}

impl RefRope {
    /// `Kandinsky5RoPE3D.forward` for `visual_rope_pos = (arange(1), arange(grid), arange(grid))` and
    /// `scale_factor` (1, 1, 1): per axis `args = outer(pos, get_freqs(d/2))`, concatenated
    /// time, height, width per token, flattened over (duration, height, width).
    pub fn new(grid: usize) -> Self {
        let args_axis = |axis: usize, positions: usize| -> Vec<Vec<f64>> {
            let half = KSR_AXES[axis] / 2;
            let freqs: Vec<f64> = (0..half)
                .map(|j| (-(10000f64.ln()) * j as f64 / half as f64).exp())
                .collect();
            (0..positions).map(|pos| freqs.iter().map(|f| pos as f64 * f).collect()).collect()
        };
        let (args_t, args_h, args_w) = (args_axis(0, 1), args_axis(1, grid), args_axis(2, grid));
        let mut rope = Self { cos: Vec::new(), sin: Vec::new() };
        for h in 0..grid {
            for w in 0..grid {
                for &arg in args_t[0].iter().chain(&args_h[h]).chain(&args_w[w]) {
                    rope.cos.push(arg.cos() as f32);
                    rope.sin.push(arg.sin() as f32);
                }
            }
        }
        rope
    }
}

/// Round to the nearest BF16 value, ties to even.
pub fn bf16_rne(x: f32) -> f32 {
    if x.is_nan() {
        return x;
    }
    let bits = x.to_bits();
    let rounding = 0x7fff + ((bits >> 16) & 1);
    f32::from_bits(bits.wrapping_add(rounding) & 0xffff_0000)
}

fn operand(values: &[f32], ops: KsrOperands) -> Cow<'_, [f32]> {
    match ops {
        KsrOperands::F32 => Cow::Borrowed(values),
        KsrOperands::Bf16 => Cow::Owned(values.iter().map(|&v| bf16_rne(v)).collect()),
    }
}

/// A dot product with eight fixed partial sums.
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut lanes = [0.0f32; 8];
    let mut a8 = a.chunks_exact(8);
    let mut b8 = b.chunks_exact(8);
    for (a, b) in (&mut a8).zip(&mut b8) {
        for lane in 0..8 {
            lanes[lane] += a[lane] * b[lane];
        }
    }
    let mut sum = ((lanes[0] + lanes[1]) + (lanes[2] + lanes[3])) + ((lanes[4] + lanes[5]) + (lanes[6] + lanes[7]));
    for (a, b) in a8.remainder().iter().zip(b8.remainder()) {
        sum += a * b;
    }
    sum
}

/// `x @ W.T + b` over `rows` rows of `x`.
fn linear(x: &[f32], rows: usize, layer: &RefLinear<'_>, ops: KsrOperands) -> Vec<f32> {
    let inputs = x.len() / rows;
    let outputs = layer.weight.len() / inputs;
    assert_eq!(rows * inputs, x.len(), "linear input");
    assert_eq!(outputs * inputs, layer.weight.len(), "linear weight [{outputs}][{inputs}]");
    if let Some(bias) = layer.bias {
        assert_eq!(bias.len(), outputs, "linear bias");
    }
    let x = operand(x, ops);
    let weight = operand(layer.weight, ops);
    let mut y = Vec::with_capacity(rows * outputs);
    for row in x.chunks_exact(inputs) {
        for (o, w) in weight.chunks_exact(inputs).enumerate() {
            y.push(dot(row, w) + layer.bias.map_or(0.0, |bias| bias[o]));
        }
    }
    y
}

/// `nn.LayerNorm(dim, elementwise_affine=False)` (eps 1e-5, biased variance) then `* (scale + 1) + shift`.
fn layer_norm_modulated(x: &[f32], shift: &[f32], scale: &[f32]) -> Vec<f32> {
    let dim = shift.len();
    let mut y = Vec::with_capacity(x.len());
    for row in x.chunks_exact(dim) {
        let mean = row.iter().map(|&v| v as f64).sum::<f64>() / dim as f64;
        let var = row.iter().map(|&v| (v as f64 - mean).powi(2)).sum::<f64>() / dim as f64;
        let inv = 1.0 / (var + KSR_LN_EPS as f64).sqrt();
        for ((&v, &shift), &scale) in row.iter().zip(shift).zip(scale) {
            y.push(((v as f64 - mean) * inv) as f32 * (scale + 1.0) + shift);
        }
    }
    y
}

/// `nn.RMSNorm(head_dim)` over every `head_dim` lanes: `x * rsqrt(mean(x^2) + eps) * gain`.
fn rms_norm_heads(x: &mut [f32], gain: &[f32]) {
    for head in x.chunks_exact_mut(gain.len()) {
        let mean_square = head.iter().map(|&v| (v as f64).powi(2)).sum::<f64>() / gain.len() as f64;
        let inv = (1.0 / (mean_square + KSR_RMS_EPS as f64).sqrt()) as f32;
        for (v, &g) in head.iter_mut().zip(gain) {
            *v = *v * inv * g;
        }
    }
}

/// `apply_rotary`: lanes `(2p, 2p+1)` of every head times `[[cos, -sin], [sin, cos]]`.
fn rope_heads(x: &mut [f32], heads: usize, rope: &RefRope) {
    let pairs = KSR_HEAD_DIM / 2;
    for (token, row) in x.chunks_exact_mut(heads * KSR_HEAD_DIM).enumerate() {
        let cos = &rope.cos[token * pairs..][..pairs];
        let sin = &rope.sin[token * pairs..][..pairs];
        for head in row.chunks_exact_mut(KSR_HEAD_DIM) {
            for (p, lanes) in head.chunks_exact_mut(2).enumerate() {
                let (x0, x1) = (lanes[0], lanes[1]);
                lanes[0] = cos[p] * x0 - sin[p] * x1;
                lanes[1] = sin[p] * x0 + cos[p] * x1;
            }
        }
    }
}

/// `scaled_dot_product_attention` per head, scale `1/sqrt(head_dim)`, no mask; `[tokens][heads*128]`.
fn attention(q: &[f32], k: &[f32], v: &[f32], heads: usize) -> Vec<f32> {
    let width = heads * KSR_HEAD_DIM;
    let (queries, keys) = (q.len() / width, k.len() / width);
    assert_eq!(k.len(), v.len(), "attention keys and values");
    let scale = 1.0 / (KSR_HEAD_DIM as f32).sqrt();
    let mut out = vec![0.0f32; q.len()];
    let mut scores = vec![0.0f64; keys];
    let mut sum = vec![0.0f64; KSR_HEAD_DIM];
    for head in 0..heads {
        let lanes = head * KSR_HEAD_DIM..(head + 1) * KSR_HEAD_DIM;
        for i in 0..queries {
            let qi = &q[i * width..][lanes.clone()];
            let mut max = f64::NEG_INFINITY;
            for (j, score) in scores.iter_mut().enumerate() {
                *score = (dot(qi, &k[j * width..][lanes.clone()]) * scale) as f64;
                max = max.max(*score);
            }
            let mut total = 0.0f64;
            for score in scores.iter_mut() {
                *score = (*score - max).exp();
                total += *score;
            }
            sum.fill(0.0);
            for (j, &p) in scores.iter().enumerate() {
                for (s, &vj) in sum.iter_mut().zip(&v[j * width..][lanes.clone()]) {
                    *s += p * vj as f64;
                }
            }
            for (o, s) in out[i * width..][lanes.clone()].iter_mut().zip(&sum) {
                *o = (s / total) as f32;
            }
        }
    }
    out
}

/// The error function in f64: `2/sqrt(pi) * exp(-x^2) * sum_n (2x^2)^n x / (1*3*..*(2n+1))`, a series
/// of positive terms (no cancellation); `|x| >= 6` is `+-1` to f64 precision.
fn erf(x: f64) -> f64 {
    let a = x.abs();
    if a.is_nan() || a == 0.0 {
        return x;
    }
    if a >= 6.0 {
        return x.signum();
    }
    let mut term = a;
    let mut sum = a;
    let mut n = 0.0;
    while term > sum * 1e-17 {
        n += 1.0;
        term *= 2.0 * a * a / (2.0 * n + 1.0);
        sum += term;
    }
    x.signum() * 2.0 / std::f64::consts::PI.sqrt() * (-a * a).exp() * sum
}

/// `nn.GELU()`: the exact form `0.5 * x * (1 + erf(x / sqrt(2)))`.
pub fn gelu_erf(x: f32) -> f32 {
    let x = x as f64;
    (0.5 * x * (1.0 + erf(x / std::f64::consts::SQRT_2))) as f32
}

fn silu(x: f32) -> f32 {
    (x as f64 / (1.0 + (-x as f64).exp())) as f32
}

/// `visual_embed + gate * update`, `gate` broadcast over rows.
fn gated_residual(x: &mut [f32], gate: &[f32], update: &[f32]) {
    for (row, update) in x.chunks_exact_mut(gate.len()).zip(update.chunks_exact(gate.len())) {
        for ((v, &g), &u) in row.iter_mut().zip(gate).zip(update) {
            *v += g * u;
        }
    }
}

/// `KandinskyImageSRBakedBlock.forward` on `x` `[tokens][dim]`, with its modulation row `mods`
/// (`6*dim`: attention shift, scale, gate, then feed-forward shift, scale, gate) and baked
/// cross-attention bias row `xattn` (`dim`).
pub fn ref_block(x: &[f32], blk: &RefBlock<'_>, mods: &[f32], xattn: &[f32], rope: &RefRope, ops: KsrOperands) -> Vec<f32> {
    let dim = xattn.len();
    let tokens = x.len() / dim;
    let heads = dim / KSR_HEAD_DIM;
    assert_eq!(tokens * dim, x.len(), "block input");
    assert_eq!(heads * KSR_HEAD_DIM, dim, "heads of {KSR_HEAD_DIM}");
    assert_eq!(mods.len(), 6 * dim, "modulation row");
    assert_eq!(rope.cos.len(), tokens * KSR_HEAD_DIM / 2, "rope tokens");
    let m = move |chunk: usize| &mods[chunk * dim..(chunk + 1) * dim];

    let h = layer_norm_modulated(x, m(0), m(1));
    let mut q = linear(&h, tokens, &blk.to_query, ops);
    let mut k = linear(&h, tokens, &blk.to_key, ops);
    let v = linear(&h, tokens, &blk.to_value, ops);
    rms_norm_heads(&mut q, blk.query_norm);
    rms_norm_heads(&mut k, blk.key_norm);
    rope_heads(&mut q, heads, rope);
    rope_heads(&mut k, heads, rope);
    let a = linear(&attention(&q, &k, &v, heads), tokens, &blk.out_layer, ops);
    let mut x = x.to_vec();
    gated_residual(&mut x, m(2), &a);
    for row in x.chunks_exact_mut(dim) {
        for (v, &b) in row.iter_mut().zip(xattn) {
            *v += b;
        }
    }

    let h = layer_norm_modulated(&x, m(3), m(4));
    let hidden: Vec<f32> = linear(&h, tokens, &RefLinear { weight: blk.ff_in, bias: None }, ops)
        .into_iter()
        .map(gelu_erf)
        .collect();
    let f = linear(&hidden, tokens, &RefLinear { weight: blk.ff_out, bias: None }, ops);
    gated_residual(&mut x, m(5), &f);
    x
}

/// `Kandinsky5Modulation` of the out layer for one time embedding row: `(shift, scale)`, `2*dim`.
/// The device path precomputes these on the host in f32, so they are never BF16-staged.
pub fn ref_out_modulation(time_embed: &[f32], layer: &RefLinear<'_>) -> Vec<f32> {
    let activated: Vec<f32> = time_embed.iter().map(|&x| silu(x)).collect();
    linear(&activated, 1, layer, KsrOperands::F32)
}

/// `Kandinsky5OutLayer` up to the unpatch: `out_layer(LN(x) * (scale + 1) + shift)`, `[tokens][64]`.
pub fn ref_out_layer(x: &[f32], layer: &RefLinear<'_>, modulation: &[f32], ops: KsrOperands) -> Vec<f32> {
    let dim = modulation.len() / 2;
    let (shift, scale) = modulation.split_at(dim);
    let h = layer_norm_modulated(x, shift, scale);
    linear(&h, x.len() / dim, layer, ops)
}

/// `x.permute(perm)` of a contiguous row-major tensor of `shape`, made contiguous.
fn permute(x: &[f32], shape: &[usize], perm: &[usize]) -> Vec<f32> {
    let mut strides = vec![1usize; shape.len()];
    for d in (0..shape.len().saturating_sub(1)).rev() {
        strides[d] = strides[d + 1] * shape[d + 1];
    }
    let out_shape: Vec<usize> = perm.iter().map(|&p| shape[p]).collect();
    let in_strides: Vec<usize> = perm.iter().map(|&p| strides[p]).collect();
    let mut index = vec![0usize; shape.len()];
    let mut out = Vec::with_capacity(x.len());
    for _ in 0..x.len() {
        out.push(x[index.iter().zip(&in_strides).map(|(i, s)| i * s).sum::<usize>()]);
        for d in (0..index.len()).rev() {
            index[d] += 1;
            if index[d] < out_shape[d] {
                break;
            }
            index[d] = 0;
        }
    }
    out
}

/// The pipeline's `lq.permute(0, 2, 3, 1)`, then `Kandinsky5VisualEmbeddings`'
/// `view(.., H/2, 2, W/2, 2, C).permute(0, 1, 3, 5, 2, 4, 6, 7).flatten(4, 7)` (batch, duration and the
/// time patch are 1 and left out).
pub fn ref_patchify(lq: &[f32], grid: usize) -> Vec<f32> {
    let (c, side) = (KSR_LATENT_CHANNELS, grid * KSR_PATCH);
    let hwc = permute(lq, &[c, side, side], &[1, 2, 0]);
    permute(&hwc, &[grid, KSR_PATCH, grid, KSR_PATCH, c], &[0, 2, 1, 3, 4])
}

/// `Kandinsky5OutLayer`'s `view(.., H', W', C, 1, 2, 2).permute(0, 1, 5, 2, 6, 3, 7, 4)` and flattens,
/// then the pipeline's `squeeze(1).permute(0, 3, 1, 2)`.
pub fn ref_unpatchify(tokens: &[f32], grid: usize) -> Vec<f32> {
    let (c, side) = (KSR_LATENT_CHANNELS, grid * KSR_PATCH);
    let hwc = permute(tokens, &[grid, grid, c, KSR_PATCH, KSR_PATCH], &[0, 3, 1, 4, 2]);
    permute(&hwc, &[side, side, c], &[2, 0, 1])
}

/// The transformer forward for one tile at baked timestep index `i`: latent `lq` `[16][2g][2g]` in,
/// prediction of the same shape out.
pub fn ref_forward(cfg: &RefConfig, w: &RefWeights<'_>, lq: &[f32], i: usize, ops: KsrOperands) -> Vec<f32> {
    let (dim, tokens) = (cfg.dim, cfg.tokens());
    assert_eq!(lq.len(), cfg.latent_len(), "latent");
    assert_eq!(w.blocks.len(), cfg.blocks, "blocks");
    assert!(i < KSR_STEPS, "timestep index {i}");
    let mut x = linear(&ref_patchify(lq, cfg.grid), tokens, &w.embed, ops);
    let rope = RefRope::new(cfg.grid);
    for blk in &w.blocks {
        let mods = &blk.modulation_table[i * 6 * dim..(i + 1) * 6 * dim];
        let xattn = &blk.xattn_bias_table[i * dim..(i + 1) * dim];
        x = ref_block(&x, blk, mods, xattn, &rope, ops);
    }
    let time_embed = &w.time_embed_table[i * cfg.time_dim..(i + 1) * cfg.time_dim];
    let modulation = ref_out_modulation(time_embed, &w.out_modulation);
    ref_unpatchify(&ref_out_layer(&x, &w.out_layer, &modulation, ops), cfg.grid)
}

/// Deterministic synthetic weights for a [`RefConfig`] from an xorshift seed, scaled so activations
/// stay near unit size. Tensors the file stores as BF16 hold BF16 values; the F32 ones
/// (`xattn_bias_table`, `time_embed_table`, the out modulation) do not.
pub struct RefSynthetic {
    embed_w: Vec<f32>,
    embed_b: Vec<f32>,
    blocks: Vec<RefSyntheticBlock>,
    time_embed: Vec<f32>,
    out_mod_w: Vec<f32>,
    out_mod_b: Vec<f32>,
    out_w: Vec<f32>,
    out_b: Vec<f32>,
}

struct RefSyntheticBlock {
    modulation: Vec<f32>,
    xattn: Vec<f32>,
    qkvo: [(Vec<f32>, Vec<f32>); 4],
    query_norm: Vec<f32>,
    key_norm: Vec<f32>,
    ff_in: Vec<f32>,
    ff_out: Vec<f32>,
}

struct XorShift(u64);

impl XorShift {
    /// Uniform in [-1, 1).
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 40) as f32 / (1u64 << 23) as f32 - 1.0
    }

    fn values(&mut self, len: usize, scale: f32, offset: f32, bf16: bool) -> Vec<f32> {
        (0..len)
            .map(|_| {
                let v = offset + scale * self.next();
                if bf16 { bf16_rne(v) } else { v }
            })
            .collect()
    }
}

impl RefSynthetic {
    pub fn new(cfg: &RefConfig, seed: u64) -> Self {
        let mut rng = XorShift(seed | 1);
        let (dim, ff, td) = (cfg.dim, cfg.ff, cfg.time_dim);
        let inv = |n: usize| 1.0 / (n as f32).sqrt();
        let blocks = (0..cfg.blocks)
            .map(|_| RefSyntheticBlock {
                modulation: rng.values(KSR_STEPS * 6 * dim, 0.2, 0.0, true),
                xattn: rng.values(KSR_STEPS * dim, 0.1, 0.0, false),
                qkvo: [(); 4].map(|_| (rng.values(dim * dim, inv(dim), 0.0, true), rng.values(dim, 0.1, 0.0, true))),
                query_norm: rng.values(KSR_HEAD_DIM, 0.1, 1.0, true),
                key_norm: rng.values(KSR_HEAD_DIM, 0.1, 1.0, true),
                ff_in: rng.values(ff * dim, inv(dim), 0.0, true),
                ff_out: rng.values(dim * ff, inv(ff), 0.0, true),
            })
            .collect();
        Self {
            embed_w: rng.values(dim * KSR_PATCH_VEC, inv(KSR_PATCH_VEC), 0.0, true),
            embed_b: rng.values(dim, 0.1, 0.0, true),
            blocks,
            time_embed: rng.values(KSR_STEPS * td, 2.0, 0.0, false),
            out_mod_w: rng.values(2 * dim * td, inv(td), 0.0, false),
            out_mod_b: rng.values(2 * dim, 0.1, 0.0, false),
            out_w: rng.values(KSR_PATCH_VEC * dim, inv(dim), 0.0, true),
            out_b: rng.values(KSR_PATCH_VEC, 0.1, 0.0, true),
        }
    }

    pub fn weights(&self) -> RefWeights<'_> {
        fn linear((weight, bias): &(Vec<f32>, Vec<f32>)) -> RefLinear<'_> {
            RefLinear { weight, bias: Some(bias) }
        }
        RefWeights {
            embed: RefLinear { weight: &self.embed_w, bias: Some(&self.embed_b) },
            blocks: self
                .blocks
                .iter()
                .map(|b| RefBlock {
                    modulation_table: &b.modulation,
                    xattn_bias_table: &b.xattn,
                    to_query: linear(&b.qkvo[0]),
                    to_key: linear(&b.qkvo[1]),
                    to_value: linear(&b.qkvo[2]),
                    query_norm: &b.query_norm,
                    key_norm: &b.key_norm,
                    out_layer: linear(&b.qkvo[3]),
                    ff_in: &b.ff_in,
                    ff_out: &b.ff_out,
                })
                .collect(),
            time_embed_table: &self.time_embed,
            out_modulation: RefLinear { weight: &self.out_mod_w, bias: Some(&self.out_mod_b) },
            out_layer: RefLinear { weight: &self.out_w, bias: Some(&self.out_b) },
        }
    }

    /// A latent tile `[16][2g][2g]` of the same generator's values.
    pub fn latent(cfg: &RefConfig, seed: u64) -> Vec<f32> {
        XorShift(seed | 1).values(cfg.latent_len(), 1.0, 0.0, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kandinsky_sr::{ksr_flow_step, KsrScale, KsrTimestep};
    use crate::kandinsky_sr_modules::{ksr_out_modulation_table, ksr_patchify, ksr_rope_tables, ksr_unpatchify};

    fn cosine(a: &[f32], b: &[f32]) -> f64 {
        let dot: f64 = a.iter().zip(b).map(|(&x, &y)| x as f64 * y as f64).sum();
        let na: f64 = a.iter().map(|&x| (x as f64).powi(2)).sum();
        let nb: f64 = b.iter().map(|&x| (x as f64).powi(2)).sum();
        dot / (na.sqrt() * nb.sqrt())
    }

    #[test]
    fn ksr_ref_ops() {
        // BF16 round to nearest even: 1 + 2^-8 is a tie that stays at 1; 1 + 3*2^-8 a tie that goes up.
        assert_eq!(bf16_rne(1.0 + 2f32.powi(-8)), 1.0);
        assert_eq!(bf16_rne(1.0 + 3.0 * 2f32.powi(-8)), 1.0 + 2f32.powi(-6));
        assert_eq!(bf16_rne(1.0 + 2f32.powi(-8) + 2f32.powi(-20)), 1.0 + 2f32.powi(-7));
        assert_eq!(bf16_rne(-2.5), -2.5);
        // erf against known values; GELU is the erf form, not the tanh one (0.841192 at 1).
        for (x, expected) in [(0.5, 0.5204998778130465), (1.0, 0.8427007929497149), (2.0, 0.9953222650189527), (3.0, 0.9999779095030014), (-1.0, -0.8427007929497149)] {
            assert!((erf(x) - expected).abs() < 1e-13, "erf({x}) = {}", erf(x));
        }
        assert!((gelu_erf(1.0) - 0.841_344_75).abs() < 1e-6);
        assert!((gelu_erf(-2.0) + 0.045_500_263).abs() < 1e-6);
        assert_eq!(gelu_erf(0.0), 0.0);
        // LayerNorm (biased variance, eps 1e-5) with the +1 on the scale.
        let y = layer_norm_modulated(&[1.0, 2.0, 3.0, 4.0], &[0.5; 4], &[1.0; 4]);
        let inv = 1.0 / (1.25f64 + 1e-5).sqrt();
        for (got, x) in y.iter().zip([1.0, 2.0, 3.0, 4.0]) {
            assert!((*got as f64 - ((x - 2.5) * inv * 2.0 + 0.5)).abs() < 1e-6);
        }
        // Per-head RMSNorm with eps = f32::EPSILON and its gain.
        let mut x = [3.0f32, 4.0, 0.0, 0.0];
        rms_norm_heads(&mut x, &[1.0, 2.0]);
        let inv = 1.0 / (12.5f64).sqrt();
        assert!((x[0] as f64 - 3.0 * inv).abs() < 1e-6 && (x[1] as f64 - 8.0 * inv).abs() < 1e-6);
        assert!(x[2..].iter().all(|v| *v == 0.0));
        // Interleaved rotation of lanes (2p, 2p+1).
        let rope = RefRope { cos: vec![0.0; 64], sin: vec![1.0; 64] };
        let mut x: Vec<f32> = (0..128).map(|i| i as f32).collect();
        rope_heads(&mut x, 1, &rope);
        assert_eq!(&x[..4], &[-1.0, 0.0, -3.0, 2.0]);
        // Softmax attention: two keys, one dominant.
        let mut q = vec![0.0f32; 128];
        q[0] = 100.0;
        let mut k = vec![0.0f32; 256];
        k[0] = 1.0;
        let v: Vec<f32> = (0..256).map(|i| if i < 128 { 1.0 } else { -1.0 }).collect();
        let out = attention(&q, &k, &v, 1);
        let p = 1.0 / (1.0 + (-100.0f64 / 128f64.sqrt()).exp());
        assert!((out[0] as f64 - (2.0 * p - 1.0)).abs() < 1e-6);
    }

    #[test]
    fn ksr_ref_matches_host_tables() {
        // Two transcriptions of the same Python: the patch orders bit for bit, RoPE within f32 rounding.
        let cfg = RefConfig::REAL;
        let lq = RefSynthetic::latent(&cfg, 7);
        let tokens = ref_patchify(&lq, cfg.grid);
        assert_eq!(tokens, ksr_patchify(&lq, cfg.grid).unwrap());
        assert_eq!(ref_unpatchify(&tokens, cfg.grid), ksr_unpatchify(&tokens, cfg.grid).unwrap());
        let rope = RefRope::new(cfg.grid);
        let host = ksr_rope_tables(cfg.grid);
        assert_eq!(rope.cos.len(), host.cos.len());
        for (a, b) in rope.cos.iter().chain(&rope.sin).zip(host.cos.iter().chain(&host.sin)) {
            assert!((a - b).abs() <= 1e-7, "{a} vs {b}");
        }
        // The out modulation: host table row against the oracle's own linear.
        let small = RefConfig::SMALL;
        let synthetic = RefSynthetic::new(&small, 3);
        let w = synthetic.weights();
        let table = ksr_out_modulation_table(w.time_embed_table, w.out_modulation.weight, w.out_modulation.bias.unwrap()).unwrap();
        for i in [0, 19, 25] {
            let row = ref_out_modulation(&w.time_embed_table[i * small.time_dim..][..small.time_dim], &w.out_modulation);
            for (a, b) in row.iter().zip(&table[i * 2 * small.dim..][..2 * small.dim]) {
                assert!((a - b).abs() <= 1e-5 * b.abs().max(1.0), "{a} vs {b}");
            }
        }
    }

    #[test]
    fn ksr_ref_t_zero_identity() {
        let cfg = RefConfig::SMALL;
        let synthetic = RefSynthetic::new(&cfg, 11);
        let lq = RefSynthetic::latent(&cfg, 12);
        let step = KsrTimestep::from_creativity(KsrScale::X4, 4).unwrap();
        let pred = ref_forward(&cfg, &synthetic.weights(), &lq, step.index(), KsrOperands::F32);
        assert!(pred.iter().all(|v| v.is_finite()));
        let corrected = ksr_flow_step(&lq, &pred, 0.0).unwrap();
        assert!(corrected.iter().zip(&lq).all(|(a, b)| a.to_bits() == b.to_bits()));
        let corrected = ksr_flow_step(&lq, &pred, step.t()).unwrap();
        assert!(corrected.iter().zip(&lq).any(|(a, b)| a != b));
    }

    #[test]
    fn ksr_ref_forward_determinism() {
        let cfg = RefConfig::SMALL;
        let synthetic = RefSynthetic::new(&cfg, 21);
        let w = synthetic.weights();
        let lq = RefSynthetic::latent(&cfg, 22);
        let a = ref_forward(&cfg, &w, &lq, 19, KsrOperands::F32);
        let b = ref_forward(&cfg, &w, &lq, 19, KsrOperands::F32);
        assert!(a.iter().zip(&b).all(|(x, y)| x.to_bits() == y.to_bits()));
        let rms = (a.iter().map(|&v| (v as f64).powi(2)).sum::<f64>() / a.len() as f64).sqrt();
        assert!(rms > 0.05 && rms < 20.0, "prediction rms {rms}");
        // BF16 operands stay close to the f32 function without being equal to it.
        let bf16 = ref_forward(&cfg, &w, &lq, 19, KsrOperands::Bf16);
        let error = (a.iter().zip(&bf16).map(|(&x, &y)| (x as f64 - y as f64).powi(2)).sum::<f64>() / a.len() as f64).sqrt();
        assert!(cosine(&a, &bf16) >= 0.999, "cosine {}", cosine(&a, &bf16));
        assert!(error > 0.0 && error <= 2e-2 * rms, "rel rms error {}", error / rms);
        // Another timestep row changes the output.
        let other = ref_forward(&cfg, &w, &lq, 0, KsrOperands::F32);
        assert!(cosine(&a, &other) < 0.9999);
    }
}
